//! The open note's Transcript view: shipping's `TranscriptContent` screens (listening,
//! finalizing, batch, empty) and its segment list (speaker label in its segment color, then the
//! words), rendered by the same `anlg_transcript` segmenter. While a meeting is live, stored
//! segments merge with the live ones and partial words show faded and italic. Uploads and
//! re-transcription run through `meeting::upload`; the view also owns the Transcript tab's
//! right-click menu, Space playback and segment selection (⌘⇧↑/↓).

mod speakers;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anlg_listener_core::LiveTranscriptSegment;
use anlg_transcript::{
    ChannelProfile, RenderTranscriptHuman, RenderedTranscriptSegment, SegmentKey, SegmentWord,
    SpeakerContext, SpeakerLabeler,
};
use desktop_runtime::{RuntimeHandle, SessionId};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontStyle, FontWeight, HighlightStyle, Hsla, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, ScrollEvent, SharedString, StyledText,
    Subscription, Task, Window, div, prelude::*, px, rgb, rgba, svg,
};
use serde_json::{Value, json};

use super::find::FindOptions;
use crate::ui::a11y::Accessible;
use crate::{
    meeting::{
        MeetingServices,
        live::{CaptureMode, LiveMeeting, LiveState, SessionMode, on_device_notice},
        model::Transcript,
        playback::{Command, State},
        speaker::{self, SelfIdentity},
        store::TranscriptStore,
        upload::{Job, Phase, Uploads},
        widgets::{dancing_sticks, spinner},
    },
    ui::{
        input::{InputEvent, TextInput},
        scroll::BottomAnchor,
        selectable_text::{self, SelectionRender, TextSelection},
        theme::{Theme, theme},
    },
    workspace::resource_list,
};

struct SegmentWords {
    row_index: usize,
    words: Vec<(Range<usize>, i64, bool)>,
}

pub struct TranscriptView {
    runtime: RuntimeHandle,
    session: SessionId,
    segments: Vec<RenderedTranscriptSegment>,
    /// Each stored word's transcript, for edits and speaker assignment.
    word_transcripts: HashMap<String, Arc<str>>,
    /// Each stored word's raw snapshot from the watch query, for stale-split validation.
    word_sources: HashMap<String, crate::meeting::store::SplitSourceWord>,
    /// The newest `content_revision` observed per transcript from the watch query.
    transcript_revisions: HashMap<Arc<str>, i64>,
    /// The newest transcript row for this session, used to target live journaled words
    /// before they are folded into `transcripts.words_json`.
    latest_transcript: Option<Arc<str>>,
    self_identity: SelfIdentity,
    /// The captures' microphone evidence, deciding whether live microphone voices are the user.
    speaker_context: Option<SpeakerContext>,
    /// When the newest transcript, the one live words belong to, started (epoch ms).
    latest_started_at: i64,
    /// The note's only participant besides the user, naming live remote voices.
    sole_remote: Option<RenderTranscriptHuman>,
    loaded: bool,
    audio: Option<PathBuf>,
    error: Option<String>,
    live: Option<Entity<LiveState>>,
    scroll: BottomAnchor,
    was_live: bool,
    user_scrolled_away: bool,
    /// Shipping's transcript edit mode (the pencil on the Transcript tab).
    edit_mode: bool,
    /// Held true while pausing writers or closing the note window.
    read_only: bool,
    editors: HashMap<String, SegmentEditor>,
    /// Confirmed splits that own a segment's draft until the RPC finishes and the watch
    /// snapshot reflects the committed revision.
    pending_splits: HashMap<String, SplitState>,
    /// The word under the pointer, by row and word index.
    hovered: Option<(usize, usize)>,
    /// Playback position in this session's audio, for the current-line highlight.
    playing_ms: Option<i64>,
    picker: Option<speakers::SpeakerPicker>,
    /// Monotonic token per opened `SpeakerPicker` so an older assignment reply cannot clear
    /// a newer picker or split preview.
    next_picker_id: u64,
    /// The note's find query, its options and the current match.
    find: Option<(String, FindOptions, usize)>,
    /// The current match's row and word, resolved once per frame.
    found_word: Option<(usize, usize)>,
    focus: FocusHandle,
    uploads: Entity<Uploads>,
    /// The Transcript tab's right-click menu, at its window position.
    tab_menu: Option<Point<Pixels>>,
    /// The right-click menu over the transcript's text, at its window position.
    text_menu: Option<Point<Pixels>>,
    /// Shipping's segment multi-selection: selected row ids and the last one clicked.
    selected: HashSet<String>,
    anchor: Option<String>,
    /// The rendered segment ids in order, for range selection.
    order: Vec<String>,
    /// Cross-segment drag text selection in non-edit mode.
    text_selection: TextSelection,
    /// Word ranges per painted segment key in non-edit mode, for hover and click-to-seek.
    word_layouts: HashMap<SharedString, SegmentWords>,
    /// Seekable word captured on plain mouse-down; played on mouse-up only without drag.
    pending_seek: Option<(usize, usize, i64)>,
    #[cfg(test)]
    sought_ms: Vec<i64>,
    /// The selection bar's Delete is saving; the bar's actions wait for it.
    deleting: bool,
    /// The selection picker was open when its Change speaker button was pressed, so that
    /// press closes it instead of reopening it.
    picker_toggle: bool,
    _playback: Option<Task<()>>,
    _watch: Task<()>,
    _live: Option<Subscription>,
    _uploads: Subscription,
}

pub enum TranscriptEvent {
    /// The Transcript tab menu's "Resume listening".
    ResumeListening,
    /// "Open Settings" where transcription needs setup or failed.
    OpenTranscriptionSettings,
}

impl EventEmitter<TranscriptEvent> for TranscriptView {}

enum SplitState {
    /// A confirmed split RPC is in flight and owns this segment's draft until its reply arrives.
    Saving {
        waiters: Vec<futures::channel::oneshot::Sender<desktop_runtime::Result<()>>>,
    },
    /// The split committed at `revision`; suppress recreating an editor for this segment ID
    /// until the watch query delivers at least `revision`.
    AwaitingRefresh { transcript: Arc<str>, revision: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceConflict {
    /// The segment ID still exists, but its stored words or speaker key changed concurrently
    /// while this editor held an unsaved draft.
    Changed,
    /// The segment ID disappeared (for example, split or reassigned in another view) while
    /// this editor held an unsaved draft.
    Removed,
}

enum EditorWatchState {
    Lagging,
    Matches {
        watch_revision: i64,
    },
    Changed {
        watch_revision: i64,
        word_ids: Vec<String>,
        sources: Vec<crate::meeting::store::SplitSourceWord>,
        key: SegmentKey,
        authoritative: String,
    },
    Removed,
}

/// One segment's text while editing (shipping's `EditableSegmentText`).
struct SegmentEditor {
    input: Entity<TextInput>,
    /// The text last saved; a failed save leaves it behind, so the next blur retries.
    original: String,
    /// In-flight text saves for this segment, in FIFO submission order.
    queued_saves: Vec<(u64, String)>,
    /// Waiters resolved when the latest in-flight save completes.
    save_waiters: Vec<futures::channel::oneshot::Sender<desktop_runtime::Result<()>>>,
    transcript: Arc<str>,
    key: SegmentKey,
    label: SharedString,
    is_self: bool,
    word_ids: Vec<String>,
    /// Transcript `content_revision` corresponding to `source_words`.
    source_revision: i64,
    /// Raw word snapshots matching `original`, used to validate edits and split previews.
    source_words: Vec<crate::meeting::store::SplitSourceWord>,
    /// Last known non-empty normalized text per word ID in this editor, so undoing a deletion
    /// after autosave emptied a cue restores tokens to their original timed record.
    cue_texts: HashMap<String, String>,
    /// Set when the underlying segment changed or disappeared while this editor held an
    /// unsaved draft; blocks writes and splits until explicitly reconciled or discarded.
    source_conflict: Option<SourceConflict>,
    /// Bumped per keystroke; a pause in typing saves, so closing the note keeps the edit.
    revision: u64,
    _subscriptions: [Subscription; 2],
}

impl SegmentEditor {
    /// Text that differs from the last save, including a save still in flight.
    fn unsaved(&self, cx: &App) -> bool {
        !self.queued_saves.is_empty()
            || normalize(&self.input.read(cx).buffer.text) != self.original
    }

    fn is_saving(&self) -> bool {
        !self.queued_saves.is_empty()
    }
}

fn update_cue_texts(
    cue_texts: &mut HashMap<String, String>,
    word_ids: &[String],
    source_words: &[crate::meeting::store::SplitSourceWord],
) {
    let allowed: HashSet<&str> = word_ids.iter().map(String::as_str).collect();
    cue_texts.retain(|id, _| allowed.contains(id.as_str()));
    for word in source_words {
        let normalized = normalize(&word.text);
        if !normalized.is_empty() {
            cue_texts.insert(word.id.clone(), normalized);
        }
    }
}

fn editor_watch_state(
    id: &str,
    editor: &SegmentEditor,
    segments: &HashMap<&str, &RenderedTranscriptSegment>,
    transcript_revisions: &HashMap<Arc<str>, i64>,
    word_sources: &HashMap<String, crate::meeting::store::SplitSourceWord>,
) -> EditorWatchState {
    let Some(&watch_revision) = transcript_revisions.get(&editor.transcript) else {
        return EditorWatchState::Removed;
    };
    if watch_revision < editor.source_revision {
        return EditorWatchState::Lagging;
    }
    let matches_pending = |sources: &[crate::meeting::store::SplitSourceWord]| -> bool {
        !editor.queued_saves.is_empty() && {
            let pending: Vec<String> = editor
                .queued_saves
                .iter()
                .map(|(_, text)| text.clone())
                .collect();
            crate::meeting::store::project_segment_text_sources(
                &editor.source_words,
                &pending,
                &editor.cue_texts,
            )
            .iter()
            .any(|projected| crate::meeting::store::split_source_words_match(sources, projected))
        }
    };
    let Some(segment) = segments.get(id) else {
        let sources: Vec<crate::meeting::store::SplitSourceWord> = editor
            .word_ids
            .iter()
            .filter_map(|word_id| word_sources.get(word_id).cloned())
            .collect();
        if sources.len() == editor.word_ids.len()
            && sources.iter().all(|word| word.text.trim().is_empty())
            && (crate::meeting::store::split_source_words_match(&sources, &editor.source_words)
                || matches_pending(&sources))
        {
            return EditorWatchState::Matches { watch_revision };
        }
        return EditorWatchState::Removed;
    };
    let word_ids: Vec<String> = segment
        .words
        .iter()
        .filter_map(|word| word.id.clone())
        .collect();
    let sources: Vec<crate::meeting::store::SplitSourceWord> = word_ids
        .iter()
        .filter_map(|word_id| word_sources.get(word_id).cloned())
        .collect();
    let same_structure =
        segment.key == editor.key && word_ids == editor.word_ids && sources.len() == word_ids.len();
    let matches_source = same_structure
        && (crate::meeting::store::split_source_words_match(&sources, &editor.source_words)
            || matches_pending(&sources));
    if matches_source {
        EditorWatchState::Matches { watch_revision }
    } else {
        EditorWatchState::Changed {
            watch_revision,
            word_ids,
            sources,
            key: segment.key.clone(),
            authoritative: segment_editor_text(&segment.words),
        }
    }
}

impl TranscriptView {
    pub fn new(runtime: RuntimeHandle, session: SessionId, cx: &mut Context<Self>) -> Self {
        // Humans named by speaker hints, session participants, and the local "This is me"
        // contact label their segments, updating live when Contacts or settings change.
        let reply = runtime.watch_query(
            "SELECT 'transcript' AS row_kind, t.id, t.started_at_ms, t.created_at, t.content_revision, t.words_json, t.speaker_hints_json, t.source,
               t.metadata_json AS transcript_metadata_json,
               NULL AS session_metadata_json,
               NULL AS self_human_setting,
               (SELECT json_group_array(json_object('id', h.id, 'name', h.name)) FROM humans h
                WHERE h.deleted_at IS NULL AND (
                  instr(t.speaker_hints_json, h.id) > 0
                  OR (
                    json_valid(t.metadata_json)
                    AND json_extract(t.metadata_json, '$.self_human_id') = h.id
                  )
                )) AS humans,
               NULL AS participants
             FROM transcripts t
             WHERE t.session_id = ? AND t.deleted_at IS NULL
             UNION ALL
             SELECT 'context' AS row_kind, '' AS id, 0 AS started_at_ms, '' AS created_at, 0 AS content_revision, '[]' AS words_json, '[]' AS speaker_hints_json, '' AS source,
               NULL AS transcript_metadata_json,
               (SELECT s.metadata_json FROM sessions s WHERE s.id = ? AND s.deleted_at IS NULL LIMIT 1) AS session_metadata_json,
               (SELECT a.value_json FROM app_settings a WHERE a.id = 'self_human_id' LIMIT 1) AS self_human_setting,
               (SELECT json_group_array(json_object('id', h.id, 'name', h.name)) FROM humans h
                WHERE h.deleted_at IS NULL AND (
                  EXISTS (
                    SELECT 1 FROM session_participants p
                    WHERE p.session_id = ? AND p.human_id = h.id AND p.deleted_at IS NULL AND p.source <> 'excluded'
                  )
                  OR EXISTS (
                    SELECT 1 FROM app_settings a
                    WHERE a.id = 'self_human_id' AND instr(a.value_json, h.id) > 0
                  )
                )) AS humans,
               (SELECT json_group_array(json_object('id', p.human_id, 'name', h.name, 'display_name', p.display_name))
                FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
                WHERE p.session_id = ? AND p.deleted_at IS NULL AND p.source <> 'excluded'
                  AND (p.human_id = '' OR p.human_id IS NOT (SELECT s.owner_user_id FROM sessions s WHERE s.id = p.session_id))) AS participants
             ORDER BY row_kind DESC, started_at_ms, created_at, id"
                .into(),
            vec![json!(session), json!(session), json!(session), json!(session)],
        );
        let watch = cx.spawn(async move |this, cx| {
            let mut watch = match async { reply?.receive().await }.await {
                Ok(watch) => watch,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(error.to_string());
                        cx.notify();
                    });
                    return;
                }
            };
            loop {
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let rendered = cx
                    .background_executor()
                    .spawn(async move { segments(&rows) })
                    .await;
                let error = watch.terminal_error().map(|error| error.to_string());
                let terminal = error.is_some();
                if this
                    .update(cx, |this, cx| {
                        match rendered {
                            Ok(rendered) => {
                                this.segments = rendered.segments;
                                this.word_transcripts = rendered.word_transcripts;
                                this.word_sources = rendered.word_sources;
                                this.latest_transcript = rendered.latest_transcript;
                                this.transcript_revisions = rendered.transcript_revisions;
                                this.self_identity = rendered.self_identity;
                                this.speaker_context = rendered.speaker_context;
                                this.latest_started_at = rendered.latest_started_at;
                                this.sole_remote = rendered.sole_remote;
                                this.clear_refreshed_splits();
                                this.hovered = None;
                                this.sync_editors(cx);
                            }
                            Err(error) => this.error = Some(error),
                        }
                        if let Some(error) = error {
                            this.error = Some(error);
                        }
                        this.loaded = true;
                        let is_live = this.live(cx).is_some();
                        this.sync_live_anchor(is_live);
                        cx.notify();
                    })
                    .is_err()
                    || terminal
                    || watch.snapshots.changed().await.is_err()
                {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        });
        let live = LiveState::global(cx);
        let observe = live.as_ref().map(|live| {
            cx.observe(live, |this, _, cx| {
                let is_live = this.live(cx).is_some();
                this.sync_live_anchor(is_live);
                cx.notify();
            })
        });
        let uploads = Uploads::global(cx);
        let observe_uploads = cx.observe(&uploads, |_, _, cx| cx.notify());
        Self {
            runtime,
            session,
            segments: Vec::new(),
            word_transcripts: HashMap::new(),
            word_sources: HashMap::new(),
            transcript_revisions: HashMap::new(),
            latest_transcript: None,
            self_identity: SelfIdentity::default(),
            speaker_context: None,
            latest_started_at: 0,
            sole_remote: None,
            loaded: false,
            audio: None,
            error: None,
            live,
            scroll: BottomAnchor::new(false),
            was_live: false,
            user_scrolled_away: false,
            edit_mode: false,
            read_only: false,
            editors: HashMap::new(),
            pending_splits: HashMap::new(),
            hovered: None,
            playing_ms: None,
            picker: None,
            next_picker_id: 0,
            find: None,
            found_word: None,
            focus: cx.focus_handle(),
            uploads,
            tab_menu: None,
            text_menu: None,
            selected: HashSet::new(),
            anchor: None,
            order: Vec::new(),
            text_selection: TextSelection::new().with_separator("\n\n"),
            word_layouts: HashMap::new(),
            pending_seek: None,
            #[cfg(test)]
            sought_ms: Vec::new(),
            deleting: false,
            picker_toggle: false,
            _playback: None,
            _watch: watch,
            _live: observe,
            _uploads: observe_uploads,
        }
    }

    /// The session's saved audio: it decides the empty screen's copy, makes words seekable
    /// and follows playback for the current line.
    pub fn set_audio(&mut self, audio: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.audio == audio {
            return;
        }
        self.audio = audio;
        self.playing_ms = None;
        self._playback = self.audio.clone().and_then(|path| {
            let playback = cx.try_global::<MeetingServices>()?.playback.clone();
            Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    let snapshot = playback.snapshot();
                    let ms = (snapshot.path.as_ref() == Some(&path))
                        .then_some(snapshot.position.as_millis() as i64)
                        .filter(|ms| *ms > 0);
                    if this
                        .update(cx, |this, cx| {
                            if this.playing_ms != ms {
                                this.playing_ms = ms;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }))
        });
        cx.notify();
    }

    pub fn edit_mode(&self) -> bool {
        self.edit_mode
    }

    pub fn has_blocking_drafts(&self, cx: &App) -> bool {
        self.editors
            .values()
            .any(|editor| editor.source_conflict.is_some() || editor.unsaved(cx))
            || self
                .pending_splits
                .values()
                .any(|state| matches!(state, SplitState::Saving { .. }))
    }

    /// Surfaces any conflicted or unsaved transcript draft so a paused close or quit never leaves
    /// the blocking draft hidden in read mode.
    pub fn reveal_conflicted_draft(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_editors(cx);
        if !self.has_blocking_drafts(cx) {
            return false;
        }
        let needs_edit_mode = self.live(cx).is_none()
            && self.editors.values().any(|editor| {
                editor.source_conflict == Some(SourceConflict::Changed)
                    || (editor.source_conflict.is_none() && editor.unsaved(cx))
            });
        if needs_edit_mode {
            self.edit_mode = true;
        }
        cx.notify();
        true
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.read_only == read_only {
            return;
        }
        self.read_only = read_only;
        for editor in self.editors.values() {
            editor
                .input
                .update(cx, |input, cx| input.set_read_only(read_only, cx));
        }
        cx.notify();
    }

    /// Cancels any unconfirmed split preview without changing speakers, starts saving unsaved
    /// transcript text drafts, and returns futures covering both normal saves and in-flight
    /// confirmed splits.
    pub fn flush(
        &mut self,
        read_only: bool,
        cx: &mut Context<Self>,
    ) -> Vec<crate::editor::persistence::Flush> {
        if read_only {
            self.set_read_only(true, cx);
        }
        if self
            .picker
            .as_ref()
            .and_then(|picker| picker.split_segment_id())
            .is_some_and(|segment_id| !self.has_saving_split(segment_id))
        {
            self.picker = None;
        }
        let mut flushes = Vec::new();
        for state in self.pending_splits.values_mut() {
            if let SplitState::Saving { waiters } = state {
                let (tx, rx) = futures::channel::oneshot::channel();
                waiters.push(tx);
                flushes.push(rx);
            }
        }
        let ids: Vec<String> = self.editors.keys().cloned().collect();
        for id in ids {
            if let Some(flush) = self.commit_inner(&id, true, cx) {
                flushes.push(flush);
            }
        }
        cx.notify();
        flushes
    }

    fn has_pending_split(&self, segment_id: &str) -> bool {
        self.pending_splits.contains_key(segment_id)
    }

    fn has_saving_split(&self, segment_id: &str) -> bool {
        matches!(
            self.pending_splits.get(segment_id),
            Some(SplitState::Saving { .. })
        )
    }

    fn split_owns_draft(&self, segment_id: &str) -> bool {
        self.pending_splits.contains_key(segment_id)
            || self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.is_split_for(segment_id))
    }

    fn clear_refreshed_splits(&mut self) {
        self.pending_splits.retain(|_, state| match state {
            SplitState::Saving { .. } => true,
            SplitState::AwaitingRefresh {
                transcript,
                revision,
            } => self
                .transcript_revisions
                .get(transcript)
                .is_some_and(|current| *current < *revision),
        });
    }

    /// Leaving edit mode saves every changed segment, as shipping's blur does. Edits that are
    /// not saved yet keep their editors, so a failed save is still there to retry.
    pub fn set_edit_mode(&mut self, edit_mode: bool, cx: &mut Context<Self>) {
        if self.edit_mode == edit_mode {
            return;
        }
        self.text_selection.clear();
        self.pending_seek = None;
        self.hovered = None;
        if !edit_mode {
            if self.picker.as_ref().is_some_and(|picker| picker.is_split()) {
                self.picker = None;
            }
            let ids: Vec<String> = self.editors.keys().cloned().collect();
            for id in ids {
                self.commit(&id, cx);
            }
            self.editors.retain(|id, editor| {
                editor.source_conflict.is_some()
                    || editor.unsaved(cx)
                    || self.pending_splits.contains_key(id)
            });
            self.clear_selection();
        }
        self.edit_mode = edit_mode;
        cx.notify();
    }

    fn editor(
        &mut self,
        row: &Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TextInput>> {
        if self.pending_splits.contains_key(&row.id) {
            return None;
        }
        if let Some(editor) = self.editors.get(&row.id) {
            return Some(editor.input.clone());
        }
        let word_ids: Vec<String> = row
            .words
            .iter()
            .filter_map(|word| word.id.clone())
            .collect();
        let transcript = self.word_transcripts.get(word_ids.first()?)?.clone();
        let source_revision = self
            .transcript_revisions
            .get(&transcript)
            .copied()
            .unwrap_or(0);
        let source_words: Vec<crate::meeting::store::SplitSourceWord> = word_ids
            .iter()
            .filter_map(|word_id| self.word_sources.get(word_id).cloned())
            .collect();
        let original = segment_editor_text(&row.words);
        let read_only = self.read_only;
        let input = cx.new(|cx| {
            let mut input = TextInput::new("", cx).inline().multiline();
            input.set_text(original.clone(), cx);
            if read_only {
                input.set_read_only(true, cx);
            }
            input
        });
        let id = row.id.clone();
        let blur = cx.on_blur(&input.focus_handle(cx), window, {
            let id = id.clone();
            move |this, _, cx| this.commit(&id, cx)
        });
        // Cmd/Ctrl-Enter finishes the segment, like shipping's editor.
        let submit = cx.subscribe_in(&input, window, {
            let id = id.clone();
            move |this, _, event, window, cx| match event {
                InputEvent::Submitted => window.blur(cx),
                InputEvent::Changed => this.save_after_pause(&id, cx),
                InputEvent::Rejected => {}
            }
        });
        let mut cue_texts = HashMap::new();
        update_cue_texts(&mut cue_texts, &word_ids, &source_words);
        self.editors.insert(
            id,
            SegmentEditor {
                input: input.clone(),
                original,
                queued_saves: Vec::new(),
                save_waiters: Vec::new(),
                transcript,
                key: row.key.clone(),
                label: row.label.clone(),
                is_self: row.is_self,
                word_ids,
                source_revision,
                source_words,
                cue_texts,
                source_conflict: None,
                revision: 0,
                _subscriptions: [blur, submit],
            },
        );
        Some(input)
    }

    fn save_after_pause(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .editors
            .get(id)
            .is_some_and(|editor| editor.source_conflict.is_some() && !editor.unsaved(cx))
        {
            self.sync_editors(cx);
            cx.notify();
            return;
        }
        let Some(editor) = self.editors.get_mut(id) else {
            return;
        };
        editor.revision += 1;
        let revision = editor.revision;
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(800))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .editors
                    .get(&id)
                    .is_some_and(|editor| editor.revision == revision)
                {
                    this.commit(&id, cx);
                }
            });
        })
        .detach();
    }

    /// Saves a segment's edited text when it changed (shipping's blur handler).
    fn commit(&mut self, id: &str, cx: &mut Context<Self>) {
        let _ = self.commit_inner(id, false, cx);
    }

    fn commit_inner(
        &mut self,
        id: &str,
        want_flush: bool,
        cx: &mut Context<Self>,
    ) -> Option<crate::editor::persistence::Flush> {
        if self.split_owns_draft(id) {
            return None;
        }
        self.sync_editors(cx);
        let editor = self.editors.get_mut(id)?;
        let text = normalize(&editor.input.read(cx).buffer.text);
        if editor.word_ids.is_empty() {
            return None;
        }
        // Text back at the last save still saves while a different save is in flight, which
        // would otherwise overwrite it. The queue is FIFO, so the later save lands last.
        match editor.queued_saves.last() {
            Some((_, saving)) if *saving == text => {
                return want_flush.then(|| {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    editor.save_waiters.push(tx);
                    rx
                });
            }
            None if text == editor.original => return None,
            _ => {}
        }
        if editor.source_conflict.is_some() {
            self.error = Some(
                "This segment changed elsewhere. Reconcile or discard your draft before saving."
                    .into(),
            );
            cx.notify();
            return want_flush.then(|| {
                let (tx, rx) = futures::channel::oneshot::channel();
                let _ = tx.send(Err(desktop_runtime::ServiceError::Conflict));
                rx
            });
        }
        let expected_source = (editor.source_words.len() == editor.word_ids.len()).then(|| {
            crate::meeting::store::SplitExpectedSource {
                words: editor.source_words.clone(),
                pending_save_texts: editor
                    .queued_saves
                    .iter()
                    .map(|(_, saved)| saved.clone())
                    .collect(),
                segment_key: Some(editor.key.clone()),
                alignment_baseline: editor.cue_texts.clone(),
            }
        });
        let reply = match TranscriptStore(self.runtime.clone()).edit_segment_text(
            editor.transcript.clone(),
            editor.word_ids.clone(),
            text.clone(),
            editor.cue_texts.clone(),
            expected_source,
        ) {
            Ok(reply) => reply,
            Err(error) => {
                self.error = Some(format!("Transcript edit not saved: {error}"));
                cx.notify();
                return want_flush.then(|| {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    let _ = tx.send(Err(error));
                    rx
                });
            }
        };
        editor.revision += 1;
        let save_revision = editor.revision;
        editor.queued_saves.push((save_revision, text.clone()));
        let flush = want_flush.then(|| {
            let (tx, rx) = futures::channel::oneshot::channel();
            editor.save_waiters.push(tx);
            rx
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = reply.receive().await;
            let _ = this.update(cx, |this, cx| {
                let mut finished_waiters = Vec::new();
                if let Some(editor) = this.editors.get_mut(&id) {
                    let is_latest = editor
                        .queued_saves
                        .last()
                        .is_some_and(|(rev, _)| *rev == save_revision);
                    if let Ok(committed) = &result
                        && committed.revision >= editor.source_revision
                    {
                        editor.queued_saves.retain(|(rev, _)| *rev > save_revision);
                        editor.original = text;
                        editor.source_revision = committed.revision;
                        editor.source_words = committed.words.clone();
                        editor.cue_texts = committed.alignment_baseline.clone();
                        update_cue_texts(
                            &mut editor.cue_texts,
                            &editor.word_ids,
                            &editor.source_words,
                        );
                    } else {
                        editor.queued_saves.retain(|(rev, _)| *rev != save_revision);
                    }
                    if is_latest || editor.queued_saves.is_empty() {
                        finished_waiters = std::mem::take(&mut editor.save_waiters);
                    }
                }
                let waiter_result = result.as_ref().map(|_| ()).map_err(Clone::clone);
                for waiter in finished_waiters {
                    let _ = waiter.send(waiter_result.clone());
                }
                match &result {
                    // Out of edit mode, a saved editor has nothing left to keep.
                    Ok(_) if !this.edit_mode => {
                        this.editors.retain(|id, editor| {
                            editor.source_conflict.is_some()
                                || editor.unsaved(cx)
                                || this.pending_splits.contains_key(id)
                        });
                    }
                    Ok(_) => {}
                    Err(error) => {
                        this.error = Some(format!("Transcript edit not saved: {error}"));
                    }
                }
                this.sync_editors(cx);
                cx.notify();
            });
        })
        .detach();
        flush
    }

    fn begin_split(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only || self.pending_splits.contains_key(id) {
            return;
        }
        self.sync_editors(cx);
        let Some(editor) = self.editors.get(id) else {
            return;
        };
        if editor.source_conflict.is_some() {
            self.error = Some(
                "This segment changed elsewhere. Reconcile or reload your draft before splitting."
                    .into(),
            );
            cx.notify();
            return;
        }
        let word_ids = editor.word_ids.clone();
        let source_words = editor.source_words.clone();
        let segment_key = editor.key.clone();
        if word_ids.is_empty() || source_words.len() != word_ids.len() {
            return;
        }
        let (text, selection) = {
            let input = editor.input.read(cx);
            (input.buffer.text.clone(), input.buffer.selection())
        };
        let Some(range) = split_range(&text, selection) else {
            return;
        };
        let target = speakers::SplitTarget {
            segment_id: id.to_owned(),
            transcript: editor.transcript.clone(),
            word_ids,
            text,
            range,
            input: editor.input.clone(),
            expected_source: crate::meeting::store::SplitExpectedSource {
                words: source_words,
                pending_save_texts: editor
                    .queued_saves
                    .iter()
                    .map(|(_, saved)| saved.clone())
                    .collect(),
                segment_key: Some(segment_key),
                alignment_baseline: editor.cue_texts.clone(),
            },
        };
        self.open_split_picker(target, window, cx);
    }

    /// Explicitly rebases a conflicted draft onto the latest authoritative source words for `id`,
    /// preserving the user's edited buffer text so subsequent saves or splits can proceed.
    fn reconcile_editor(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let is_live = self.live(cx).is_some();
        let Some(segment) = self.segments.iter().find(|segment| segment.id == id) else {
            return false;
        };
        let word_ids: Vec<String> = segment
            .words
            .iter()
            .filter_map(|word| word.id.clone())
            .collect();
        let sources: Vec<crate::meeting::store::SplitSourceWord> = word_ids
            .iter()
            .filter_map(|word_id| self.word_sources.get(word_id).cloned())
            .collect();
        if word_ids.is_empty() || sources.len() != word_ids.len() {
            return false;
        }
        let Some(editor) = self.editors.get_mut(id) else {
            return false;
        };
        let watch_revision = self
            .transcript_revisions
            .get(&editor.transcript)
            .copied()
            .unwrap_or(editor.source_revision);
        editor.word_ids = word_ids;
        editor.key = segment.key.clone();
        editor.label = segment.speaker_label.clone().into();
        editor.is_self = is_self_segment(segment, Some(&self.self_identity));
        editor.source_revision = watch_revision;
        editor.source_words = sources;
        editor.original = segment_editor_text(&segment.words);
        update_cue_texts(
            &mut editor.cue_texts,
            &editor.word_ids,
            &editor.source_words,
        );
        editor.source_conflict = None;
        if !self.edit_mode && !is_live {
            self.edit_mode = true;
        }
        self.error = None;
        cx.notify();
        true
    }

    /// Discards a conflicted or detached draft: reloads authoritative text when the segment still
    /// exists, or drops the orphaned recovery editor when its row was removed.
    fn discard_editor_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.is_split_for(id))
            && !self.has_saving_split(id)
        {
            self.picker = None;
        }
        if let Some(segment) = self.segments.iter().find(|segment| segment.id == id) {
            let word_ids: Vec<String> = segment
                .words
                .iter()
                .filter_map(|word| word.id.clone())
                .collect();
            let sources: Vec<crate::meeting::store::SplitSourceWord> = word_ids
                .iter()
                .filter_map(|word_id| self.word_sources.get(word_id).cloned())
                .collect();
            let authoritative = segment_editor_text(&segment.words);
            let is_self = is_self_segment(segment, Some(&self.self_identity));
            if let Some(editor) = self.editors.get_mut(id) {
                let watch_revision = self
                    .transcript_revisions
                    .get(&editor.transcript)
                    .copied()
                    .unwrap_or(editor.source_revision);
                if !word_ids.is_empty() {
                    editor.word_ids = word_ids;
                }
                editor.key = segment.key.clone();
                editor.label = segment.speaker_label.clone().into();
                editor.is_self = is_self;
                editor.source_revision = watch_revision;
                if sources.len() == editor.word_ids.len() {
                    editor.source_words = sources;
                }
                update_cue_texts(
                    &mut editor.cue_texts,
                    &editor.word_ids,
                    &editor.source_words,
                );
                editor.original = authoritative.clone();
                editor.source_conflict = None;
                editor
                    .input
                    .update(cx, |input, cx| input.set_text(authoritative, cx));
            }
            if !self.edit_mode && !self.pending_splits.contains_key(id) {
                self.editors.remove(id);
            }
        } else {
            self.editors.remove(id);
        }
        self.error = None;
        cx.notify();
    }

    fn sync_editors(&mut self, cx: &mut Context<Self>) {
        let segments: HashMap<&str, &RenderedTranscriptSegment> = self
            .segments
            .iter()
            .map(|segment| (segment.id.as_str(), segment))
            .collect();
        if let Some(split_id) = self
            .picker
            .as_ref()
            .and_then(|picker| picker.split_segment_id())
            .map(str::to_owned)
            && !self.has_saving_split(&split_id)
            && !segments.contains_key(split_id.as_str())
        {
            let removed = self.editors.get(&split_id).is_none_or(|editor| {
                matches!(
                    editor_watch_state(
                        &split_id,
                        editor,
                        &segments,
                        &self.transcript_revisions,
                        &self.word_sources,
                    ),
                    EditorWatchState::Removed
                )
            });
            if removed {
                self.picker = None;
            }
        }
        if self.editors.is_empty() {
            return;
        }
        let active_split = self
            .picker
            .as_ref()
            .and_then(|picker| picker.split_segment_id())
            .map(str::to_owned);
        let pending_splits = &self.pending_splits;
        let transcript_revisions = &self.transcript_revisions;
        let word_sources = &self.word_sources;
        let self_identity = &self.self_identity;
        self.editors.retain(|id, editor| {
            let keep_for_split =
                active_split.as_deref() == Some(id.as_str()) || pending_splits.contains_key(id);
            match editor_watch_state(id, editor, &segments, transcript_revisions, word_sources) {
                EditorWatchState::Lagging => true,
                EditorWatchState::Matches { watch_revision } => {
                    editor.source_conflict = None;
                    if let Some(segment) = segments.get(id.as_str()) {
                        editor.label = segment.speaker_label.clone().into();
                        editor.is_self = is_self_segment(segment, Some(self_identity));
                    }
                    if !keep_for_split && !editor.is_saving() {
                        editor.source_revision = watch_revision;
                    }
                    segments.contains_key(id.as_str()) || keep_for_split || editor.unsaved(cx)
                }
                EditorWatchState::Changed {
                    watch_revision,
                    word_ids,
                    sources,
                    key,
                    authoritative,
                } => {
                    if !keep_for_split && !editor.unsaved(cx) {
                        if !word_ids.is_empty() {
                            editor.word_ids = word_ids;
                        }
                        editor.key = key;
                        if let Some(segment) = segments.get(id.as_str()) {
                            editor.label = segment.speaker_label.clone().into();
                            editor.is_self = is_self_segment(segment, Some(self_identity));
                        }
                        editor.source_revision = watch_revision;
                        if sources.len() == editor.word_ids.len() {
                            editor.source_words = sources;
                        }
                        update_cue_texts(
                            &mut editor.cue_texts,
                            &editor.word_ids,
                            &editor.source_words,
                        );
                        editor.source_conflict = None;
                        if editor.original != authoritative {
                            editor.original = authoritative.clone();
                            editor
                                .input
                                .update(cx, |input, cx| input.set_text(authoritative, cx));
                        }
                    } else if !keep_for_split {
                        editor.source_conflict = Some(SourceConflict::Changed);
                    }
                    true
                }
                EditorWatchState::Removed => {
                    if keep_for_split {
                        true
                    } else if editor.unsaved(cx) {
                        editor.source_conflict = Some(SourceConflict::Removed);
                        true
                    } else {
                        false
                    }
                }
            }
        });
    }

    /// Shipping's `seekAndPlay` for a clicked word.
    fn seek(&mut self, start_ms: i64, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.sought_ms.push(start_ms);
        let (Some(audio), Some(services)) = (&self.audio, cx.try_global::<MeetingServices>())
        else {
            return;
        };
        let playback = services.playback.clone();
        // The player is shared: another window's note may have its own recording loaded.
        if playback.snapshot().path.as_ref() != Some(audio) {
            let _ = playback.send(Command::Open(audio.clone()));
        }
        let _ = playback.send(Command::Seek(Duration::from_millis(start_ms.max(0) as u64)));
        let _ = playback.send(Command::Play);
    }

    fn live(&self, cx: &App) -> Option<LiveMeeting> {
        self.live
            .as_ref()
            .and_then(|live| live.read(cx).session(&self.session).cloned())
            .filter(LiveMeeting::live)
    }

    /// Pins the bottom anchor once a session becomes live unless the reader has scrolled away.
    fn sync_live_anchor(&mut self, is_live: bool) {
        if is_live && !self.was_live && !self.user_scrolled_away {
            self.scroll.pin();
        }
        self.was_live = is_live;
    }
}

/// Shipping's `useTranscriptScreen`.
#[derive(Debug, PartialEq)]
enum Screen {
    RunningBatch {
        phase: Phase,
        percentage: f64,
    },
    Listening {
        finalizing: bool,
    },
    Batch {
        requested_live: bool,
    },
    /// Recording without transcription until its setup is fixed.
    SetupRequired(crate::meeting::config::Setup),
    Empty {
        audio: bool,
        error: Option<SharedString>,
    },
    Ready,
}

fn screen(job: Option<&Job>, live: Option<&LiveMeeting>, has_words: bool, audio: bool) -> Screen {
    if let Some(Job::Running { phase, percentage }) = job {
        return Screen::RunningBatch {
            phase: *phase,
            percentage: *percentage,
        };
    }
    let visible = has_words || live.is_some_and(|live| !live.segments.is_empty());
    let active = live.is_some_and(|live| live.mode == SessionMode::Active);
    // Finalizing a recording without transcription only saves its audio. Words the note already
    // has stay in view; the recording's own notice says it has no transcript.
    if !visible
        && let Some(live) = live
        && live.mode != SessionMode::Inactive
        && let CaptureMode::SetupRequired(setup) = live.capture
    {
        return Screen::SetupRequired(setup);
    }
    if active && live.is_some_and(|live| live.capture == CaptureMode::RecordOnly) {
        return Screen::Batch {
            requested_live: false,
        };
    }
    if !visible && live.is_some_and(|live| live.paused.is_some()) {
        return Screen::Batch {
            requested_live: true,
        };
    }
    if !visible && let Some(live) = live {
        return Screen::Listening {
            finalizing: live.mode == SessionMode::Finalizing,
        };
    }
    if !visible {
        // Like shipping's `TranscriptEmptyState`, a failed run's error stays on the empty screen.
        let error = match job {
            Some(Job::Failed(error)) => Some(error.clone()),
            _ => None,
        };
        return Screen::Empty { audio, error };
    }
    Screen::Ready
}

struct RenderedTranscripts {
    segments: Vec<RenderedTranscriptSegment>,
    word_transcripts: HashMap<String, Arc<str>>,
    word_sources: HashMap<String, crate::meeting::store::SplitSourceWord>,
    latest_transcript: Option<Arc<str>>,
    transcript_revisions: HashMap<Arc<str>, i64>,
    self_identity: SelfIdentity,
    speaker_context: Option<SpeakerContext>,
    latest_started_at: i64,
    sole_remote: Option<RenderTranscriptHuman>,
}

fn segments(rows: &[Value]) -> Result<RenderedTranscripts, String> {
    let parse = |row: &Value, key: &str| -> Result<Vec<Value>, String> {
        serde_json::from_str(row[key].as_str().unwrap_or("[]")).map_err(|error| error.to_string())
    };
    let mut transcripts = Vec::new();
    let mut word_transcripts = HashMap::new();
    let mut word_sources = HashMap::new();
    let mut transcript_revisions = HashMap::new();
    let mut latest_transcript = None;
    let mut latest_started_at = 0;
    let mut humans = Vec::new();
    let mut participants: Vec<RenderTranscriptHuman> = Vec::new();
    let mut speaker_context = None;
    let mut raw_self_human_id = None;
    for row in rows {
        for human in parse(row, "humans")? {
            if let (Some(human_id), Some(name)) = (human["id"].as_str(), human["name"].as_str())
                && !humans
                    .iter()
                    .any(|known: &RenderTranscriptHuman| known.human_id == human_id)
            {
                humans.push(RenderTranscriptHuman {
                    human_id: human_id.into(),
                    name: name.into(),
                });
            }
        }
        if row["row_kind"].as_str() == Some("context") {
            speaker_context = speaker::parse_speaker_context(row["session_metadata_json"].as_str());
            raw_self_human_id = row["self_human_setting"]
                .as_str()
                .and_then(speaker::parse_self_human_id);
            for participant in parse(row, "participants")? {
                let participant = speaker::render_participant(
                    participant["id"].as_str().unwrap_or_default(),
                    participant["name"].as_str(),
                    participant["display_name"].as_str(),
                );
                if participant.human_id.is_empty()
                    || !participants
                        .iter()
                        .any(|known| known.human_id == participant.human_id)
                {
                    participants.push(participant);
                }
            }
            continue;
        }
        let id: Arc<str> = row["id"].as_str().unwrap_or_default().into();
        if !id.is_empty() {
            transcript_revisions.insert(id.clone(), row["content_revision"].as_i64().unwrap_or(0));
            latest_transcript = Some(id.clone());
            latest_started_at = row["started_at_ms"].as_i64().unwrap_or(0);
        }
        let words = parse(row, "words_json")?
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        for word in &words {
            let word: &crate::meeting::model::Word = word;
            word_transcripts.insert(word.id.clone(), id.clone());
            word_sources.insert(
                word.id.clone(),
                crate::meeting::store::SplitSourceWord::from(word),
            );
        }
        let transcript = Transcript {
            id: id.clone(),
            started_at: row["started_at_ms"].as_i64().unwrap_or(0),
            revision: 0,
            sequence: 0,
            words,
            hints: parse(row, "speaker_hints_json")?,
        };
        transcripts.push(speaker::RenderTranscriptEntry {
            input: transcript
                .render_input()
                .map_err(|error| error.to_string())?,
            self_human_id: speaker::parse_metadata_self_override(
                row["transcript_metadata_json"].as_str(),
            ),
            default_direct_mic_self: !speaker::is_imported_source(row["source"].as_str()),
        });
    }
    let self_identity = raw_self_human_id
        .and_then(|id| {
            humans
                .iter()
                .find(|human| human.human_id == id)
                .map(|human| SelfIdentity::from_human(Some(id), Some(&human.name)))
        })
        .unwrap_or_default();
    let (segments, sole_remote) = speaker::render_session_transcript(
        transcripts,
        speaker_context.clone(),
        &participants,
        self_identity.human_id.clone(),
        humans,
    );
    Ok(RenderedTranscripts {
        segments,
        word_transcripts,
        word_sources,
        latest_transcript,
        transcript_revisions,
        self_identity,
        speaker_context,
        latest_started_at,
        sole_remote,
    })
}

/// Shipping's `normalizeEditableTranscriptText`.
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn segment_editor_text(words: &[SegmentWord]) -> String {
    normalize(
        &words
            .iter()
            .map(|word| word.text.trim())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Resolves the target byte range in `text` to isolate into its own speaker block on `Enter` in
/// write mode: a non-empty trimmed selection targets just that slice; a collapsed cursor (or
/// whitespace-only selection) targets the remaining text after it.
fn split_range(text: &str, selection: Range<usize>) -> Option<Range<usize>> {
    let start = selection.start.min(text.len());
    let end = selection.end.min(text.len()).max(start);
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return None;
    }
    if start < end && !text[start..end].trim().is_empty() {
        return Some(start..end);
    }
    if !text[end..].trim().is_empty() {
        return Some(end..text.len());
    }
    None
}

/// One rendered segment: who spoke, and their words.
#[derive(Debug)]
struct Row {
    id: String,
    transcript: Option<Arc<str>>,
    key: SegmentKey,
    label: SharedString,
    /// The local user spoke it, so the screen shows [`speaker::self_display_label`] for `label`.
    is_self: bool,
    start_ms: i64,
    words: Vec<SegmentWord>,
    text: String,
}

fn is_self_segment(
    segment: &RenderedTranscriptSegment,
    self_identity: Option<&SelfIdentity>,
) -> bool {
    let Some(self_id) = self_identity.and_then(|identity| identity.human_id.as_deref()) else {
        return false;
    };
    segment.key.speaker_human_id.as_deref() == Some(self_id)
        || segment
            .provisional_speaker
            .as_ref()
            .and_then(|speaker| speaker.human_id.as_deref())
            == Some(self_id)
}

fn row_transcript(
    words: &[SegmentWord],
    word_transcripts: &HashMap<String, Arc<str>>,
    fallback: Option<&Arc<str>>,
) -> Option<Arc<str>> {
    words
        .iter()
        .filter_map(|word| word.id.as_deref())
        .find_map(|id| word_transcripts.get(id))
        .or(fallback)
        .cloned()
}

/// Shipping's `mergeRenderedAndLiveSegments` then `mergeAdjacentSpeakerSegments`: stored words
/// the live stream still carries come from the live side (inheriting persisted speaker
/// assignments so live edits show immediately), and consecutive segments from one speaker within
/// the same transcript join.
#[allow(clippy::too_many_arguments)]
fn merge(
    stored: &[RenderedTranscriptSegment],
    live: &[Arc<LiveTranscriptSegment>],
    word_transcripts: &HashMap<String, Arc<str>>,
    live_transcript: Option<&Arc<str>>,
    self_identity: Option<&SelfIdentity>,
    speaker_context: Option<&SpeakerContext>,
    live_started_at: i64,
    sole_remote: Option<&RenderTranscriptHuman>,
) -> Vec<Row> {
    let live_ids: HashSet<&str> = live.iter().map(|segment| segment.id.as_str()).collect();
    let live_words: HashSet<&str> = live
        .iter()
        .flat_map(|segment| segment.words.iter().filter_map(|word| word.id.as_deref()))
        .collect();
    // Words already stored keep the speaker the stored transcript resolved for them.
    let mut stored_word_speakers: HashMap<&str, (&SegmentKey, &str, bool, bool)> = HashMap::new();
    // Rows the user spoke, named or inferred from the microphone, so no other voice takes their
    // label even when no "This is me" contact marks them as self.
    let mut owner_rows: HashSet<String> = HashSet::new();
    for segment in stored {
        let is_self = is_self_segment(segment, self_identity);
        let owner = is_self || speaker::owns_microphone(segment);
        if owner {
            owner_rows.insert(segment.id.clone());
        }
        for word in &segment.words {
            if let Some(id) = word.id.as_deref() {
                stored_word_speakers.insert(
                    id,
                    (&segment.key, segment.speaker_label.as_str(), is_self, owner),
                );
            }
        }
    }
    let mut labeler = SpeakerLabeler::new();
    let mut rows: Vec<Row> = Vec::new();
    for segment in stored {
        if segment.key.speaker_human_id.is_none() && segment.provisional_speaker.is_none() {
            labeler.unknown_speaker_number(&segment.key);
        }
        if live_ids.contains(segment.id.as_str()) {
            continue;
        }
        let words: Vec<SegmentWord> = segment
            .words
            .iter()
            .filter(|word| !word.id.as_deref().is_some_and(|id| live_words.contains(id)))
            .cloned()
            .collect();
        if words.is_empty() && !segment.words.is_empty() {
            continue;
        }
        let transcript = row_transcript(&words, word_transcripts, None);
        rows.push(Row {
            id: segment.id.clone(),
            transcript,
            key: segment.key.clone(),
            label: segment.speaker_label.clone().into(),
            is_self: is_self_segment(segment, self_identity),
            start_ms: segment.start_ms,
            words,
            text: segment.text.clone(),
        });
    }
    // A live microphone word is the user's only where the stored transcript would name them
    // for that moment, so a later shared room microphone never inherits an earlier headset's.
    let microphone_owner = |start_ms: i64, end_ms: i64| {
        speaker_context.is_none_or(|context| {
            context.owner_microphone_at(
                live_started_at.saturating_add(start_ms),
                live_started_at.saturating_add(end_ms),
            )
        })
    };
    for segment in live {
        let fallback_label = |rows: &[Row],
                              owner_rows: &HashSet<String>,
                              labeler: &mut SpeakerLabeler,
                              owner: bool|
         -> (SharedString, bool, bool) {
            if segment.key.channel == ChannelProfile::DirectMic
                && segment.key.speaker_human_id.is_none()
                && owner
                && let Some(identity) = self_identity
            {
                return (
                    SharedString::from(identity.label().to_owned()),
                    identity.human_id.is_some(),
                    true,
                );
            }
            if let Some(human_id) = segment.key.speaker_human_id.as_deref()
                && let Some(identity) = self_identity
                && identity.human_id.as_deref() == Some(human_id)
            {
                return (SharedString::from(identity.label().to_owned()), true, true);
            }
            if segment.key.channel == ChannelProfile::RemoteParty
                && segment.key.speaker_human_id.is_none()
                && let Some(remote) = sole_remote
            {
                return (SharedString::from(remote.name.clone()), false, false);
            }
            rows.iter()
                .find(|row| row.key == segment.key && !owner_rows.contains(&row.id))
                .map(|row| (row.label.clone(), false, false))
                .unwrap_or_else(|| {
                    (
                        format!("Speaker {}", labeler.unknown_speaker_number(&segment.key)).into(),
                        false,
                        false,
                    )
                })
        };
        let transcript = row_transcript(&segment.words, word_transcripts, live_transcript);
        if segment.words.is_empty() {
            let (label, is_self, owner) = fallback_label(
                &rows,
                &owner_rows,
                &mut labeler,
                microphone_owner(segment.start_ms, segment.end_ms),
            );
            if owner {
                owner_rows.insert(segment.id.clone());
            }
            rows.push(Row {
                id: segment.id.clone(),
                transcript,
                key: segment.key.clone(),
                label,
                is_self,
                start_ms: segment.start_ms,
                words: Vec::new(),
                text: segment.text.clone(),
            });
            continue;
        }
        let mut runs: Vec<(SegmentKey, SharedString, bool, bool, Vec<SegmentWord>)> = Vec::new();
        let mut cached_fallback: [Option<(SharedString, bool, bool)>; 2] = [None, None];
        for word in &segment.words {
            let resolved = word
                .id
                .as_deref()
                .and_then(|id| stored_word_speakers.get(id))
                .map(|(key, label, is_self, owner)| {
                    (
                        (*key).clone(),
                        SharedString::from((*label).to_owned()),
                        *is_self,
                        *owner,
                    )
                });
            let owner = microphone_owner(word.start_ms, word.end_ms);
            let mut fallback = |rows: &[Row], labeler: &mut SpeakerLabeler| {
                let (label, is_self, run_owner) = cached_fallback[usize::from(owner)]
                    .get_or_insert_with(|| fallback_label(rows, &owner_rows, labeler, owner))
                    .clone();
                (segment.key.clone(), label, is_self, run_owner)
            };
            let (key, label, is_self, run_owner) = match resolved {
                Some(found) => found,
                None if !word.is_final => runs
                    .last()
                    .filter(|(_, _, _, run_owner, _)| !*run_owner || owner)
                    .map(|(key, label, is_self, run_owner, _)| {
                        (key.clone(), label.clone(), *is_self, *run_owner)
                    })
                    .unwrap_or_else(|| fallback(&rows, &mut labeler)),
                None => fallback(&rows, &mut labeler),
            };
            match runs.last_mut() {
                Some((last_key, last_label, last_is_self, last_owner, words))
                    if *last_key == key
                        && *last_label == label
                        && *last_is_self == is_self
                        && *last_owner == run_owner =>
                {
                    words.push(word.clone());
                }
                _ => runs.push((key, label, is_self, run_owner, vec![word.clone()])),
            }
        }
        if runs.len() == 1 {
            let (key, label, is_self, owner, words) = runs.into_iter().next().unwrap();
            if owner {
                owner_rows.insert(segment.id.clone());
            }
            rows.push(Row {
                id: segment.id.clone(),
                transcript,
                key,
                label,
                is_self,
                start_ms: segment.start_ms,
                words,
                text: segment.text.clone(),
            });
        } else {
            for (index, (key, label, is_self, owner, words)) in runs.into_iter().enumerate() {
                let start_ms = words.first().map_or(segment.start_ms, |w| w.start_ms);
                let text = words
                    .iter()
                    .map(|word| word.text.trim())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let run_transcript = row_transcript(&words, word_transcripts, live_transcript);
                let id = if index == 0 {
                    segment.id.clone()
                } else {
                    format!("{}:{index}", segment.id)
                };
                if owner {
                    owner_rows.insert(id.clone());
                }
                rows.push(Row {
                    id,
                    transcript: run_transcript,
                    key,
                    label,
                    is_self,
                    start_ms,
                    words,
                    text,
                });
            }
        }
    }
    if live.is_empty() {
        return rows;
    }
    rows.sort_by_key(|row| row.start_ms);
    let mut merged: Vec<Row> = Vec::new();
    for row in rows {
        match merged.last_mut() {
            Some(last)
                if last.key == row.key
                    && last.transcript == row.transcript
                    && last.label == row.label
                    && last.is_self == row.is_self =>
            {
                last.words.extend(row.words);
                last.text.push(' ');
                last.text.push_str(&row.text);
            }
            _ => merged.push(row),
        }
    }
    merged
}

type RowText = (
    String,
    Vec<(Range<usize>, HighlightStyle)>,
    Vec<Range<usize>>,
);

/// A segment's words joined by spaces: partial words `opacity-60 italic`, the sentence being
/// played on yellow (shipping's `data-line-current`), the hovered seekable word on the accent.
/// Also returns each word's byte range, for clicks.
fn row_text(
    row: &Row,
    current_ms: Option<i64>,
    hovered: Option<usize>,
    dark: bool,
    accent: Hsla,
) -> RowText {
    if row.words.is_empty() {
        let text = row.text.split_whitespace().collect::<Vec<_>>().join(" ");
        return (text, Vec::new(), Vec::new());
    }
    let partial = HighlightStyle {
        font_style: Some(FontStyle::Italic),
        fade_out: Some(0.4),
        ..Default::default()
    };
    let current_line = HighlightStyle {
        background_color: Some(
            if dark {
                rgba(0x713f124d)
            } else {
                rgba(0xfef9c380)
            }
            .into(),
        ),
        ..Default::default()
    };
    let mut text = String::new();
    let mut highlights = Vec::new();
    let mut ranges = Vec::new();
    for line in sentence_lines(&row.words) {
        let start = text.len();
        let words = &row.words[line.clone()];
        for word in words {
            if !text.is_empty() {
                text.push(' ');
            }
            let begin = text.len();
            text.push_str(word.text.trim());
            ranges.push(begin..text.len());
        }
        let first = words.first().map_or(0, |word| word.start_ms);
        let last = words.last().map_or(0, |word| word.end_ms);
        if current_ms.is_some_and(|ms| ms >= first && ms <= last) {
            highlights.push((start..text.len(), current_line));
        }
    }
    for (index, word) in row.words.iter().enumerate() {
        if !word.is_final {
            highlights.push((ranges[index].clone(), partial));
        }
    }
    // The hovered word can outlive its row's words when a sync shortens the segment.
    if let Some(index) = hovered.filter(|index| row.words.get(*index).is_some_and(seekable)) {
        highlights.push((
            ranges[index].clone(),
            HighlightStyle {
                background_color: Some(accent.opacity(0.6)),
                ..Default::default()
            },
        ));
    }
    (text, highlights, ranges)
}

/// Shipping's `groupWordsIntoLines`: sentences end at `.`, `?` or `!`.
fn sentence_lines(words: &[SegmentWord]) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, word) in words.iter().enumerate() {
        if word.text.trim().ends_with(['.', '?', '!']) {
            lines.push(start..index + 1);
            start = index + 1;
        }
    }
    if start < words.len() {
        lines.push(start..words.len());
    }
    lines
}

/// Shipping's `isTranscriptWordSeekable` rejects only synthetic text timing, which rendered
/// segments do not carry; partial live words are never played back.
fn seekable(word: &SegmentWord) -> bool {
    word.is_final
}

/// Shipping's `getSegmentColor`: golden-angle hues in OKLCH, remote speakers rotated 180°.
fn segment_color(key: &SegmentKey, dark: bool) -> Hsla {
    let mut index = key.speaker_index.unwrap_or(0) as u32 as f64;
    if let Some(human) = &key.speaker_human_id {
        let mut hash = 0u32;
        for unit in human.encode_utf16() {
            hash = hash.wrapping_mul(31).wrapping_add(u32::from(unit));
        }
        index = f64::from(hash);
    }
    let offset = if key.speaker_human_id.is_none() && key.channel == ChannelProfile::RemoteParty {
        180.
    } else {
        0.
    };
    let hue = (10. + index * 137.508 + offset) % 360.;
    oklch(if dark { 0.72 } else { 0.55 }, 0.15, hue)
}

fn oklch(lightness: f64, chroma: f64, hue: f64) -> Hsla {
    let (a, b) = (
        chroma * hue.to_radians().cos(),
        chroma * hue.to_radians().sin(),
    );
    let l = (lightness + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m = (lightness - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s = (lightness - 0.089_484_177_5 * a - 1.291_485_548 * b).powi(3);
    let channel = |linear: f64| {
        let linear = linear.clamp(0., 1.);
        let value = if linear <= 0.003_130_8 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1. / 2.4) - 0.055
        };
        (value * 255.).round() as u32
    };
    let red = channel(4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s);
    let green = channel(-1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s);
    let blue = channel(-0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701 * s);
    rgb((red << 16) | (green << 8) | blue).into()
}

/// Shipping's centered transcript status: icon, `text-base` title and muted description.
fn status(
    colors: Theme,
    icon: gpui::AnyElement,
    title: &'static str,
    description: impl Into<SharedString>,
) -> gpui::Div {
    // Shipping's transcript container adds `pt-2` above every screen.
    div()
        .size_full()
        .min_h(px(400.))
        .pt_2()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .text_center()
        .child(div().mb_5().child(icon))
        .child(
            div()
                .max_w(px(448.))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .text_sm()
                        .line_height(px(22.75))
                        .text_color(colors.muted_foreground)
                        .child(description.into()),
                ),
        )
}

fn waveform(colors: Theme) -> gpui::AnyElement {
    svg()
        .path("meeting/AudioWaveformIcon.svg")
        .size(px(36.))
        .text_color(colors.muted_foreground)
        .into_any_element()
}

/// Shipping's `LiveTranscriptInterruptedNotice`.
fn paused_notice(colors: Theme, message: SharedString) -> impl IntoElement {
    div().w_full().flex().justify_center().child(
        div()
            .max_w(px(448.))
            .px_6()
            .text_center()
            .text_sm()
            .line_height(px(22.75))
            .text_color(colors.muted_foreground)
            .child(message),
    )
}

/// A small shadcn `Button` (`size="sm"`): primary, or outline with an optional icon.
fn button(
    id: &'static str,
    colors: Theme,
    label: &'static str,
    icon: Option<(&'static str, f32)>,
    primary: bool,
) -> gpui::Stateful<gpui::Div> {
    let color = if primary {
        colors.primary_foreground
    } else {
        colors.foreground
    };
    div()
        .id(id)
        .a11y_button(label)
        .h_7()
        .px_3()
        .rounded(crate::ui::theme::radius::FULL)
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .cursor_pointer()
        .shadow_xs()
        .text_color(color)
        .map(|button| {
            if primary {
                button
                    .bg(colors.primary)
                    .hover(move |style| style.bg(colors.primary.opacity(0.9)))
            } else {
                button
                    .border_1()
                    .border_color(colors.input)
                    .bg(colors.background)
                    .hover(move |style| style.bg(colors.accent))
            }
        })
        .when_some(icon, |button, (path, size)| {
            button.child(svg().path(path).size(px(size)).text_color(color))
        })
        .child(label)
}

/// Shipping's batching `TranscriptEmptyState`: spinner, phase, progress and, once audio is
/// imported, Stop transcription.
fn batching(
    colors: Theme,
    phase: Phase,
    percentage: f64,
    stop: Option<gpui::Stateful<gpui::Div>>,
    cx: &App,
) -> gpui::Div {
    div()
        .size_full()
        .min_h(px(400.))
        .pt_2()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .text_center()
        .child(div().mb_5().pb(px(6.5)).child(spinner(
            "transcript-batching",
            36.,
            colors.muted_foreground,
        )))
        .child(
            div()
                .when(stop.is_some(), |view| view.mb_6())
                .child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(match phase {
                            Phase::Importing => crate::i18n::t("Importing audio...", cx),
                            Phase::Transcribing => crate::i18n::t("Generating transcript...", cx),
                        }),
                )
                .when(percentage > 0., |view| {
                    let pct = format!("{}", (percentage * 100.).round());
                    view.child(
                        div()
                            .mt_2()
                            .text_sm()
                            .line_height(px(22.75))
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::tf("{0}% complete", &[("0", &pct)], cx)),
                    )
                }),
        )
        .children(stop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabAction {
    Copy,
    ResumeListening,
    Retranscribe,
    ClearTranscript,
    DeleteRecording,
}

/// Shipping translates Copy and Re-transcribe in the Transcript tab menu; its other labels are
/// English.
fn tab_menu_label(action: TabAction, label: &'static str, cx: &App) -> crate::i18n::LocalizedText {
    match action {
        TabAction::Copy | TabAction::Retranscribe => crate::i18n::t_resolved(label, cx),
        _ => crate::i18n::LocalizedText::english(label),
    }
}

/// Shipping's `formatTranscriptExportSegments`.
fn transcript_text(segments: &[RenderedTranscriptSegment]) -> String {
    segments
        .iter()
        .map(|segment| format!("{}: {}", segment.speaker_label, segment.text))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Shipping's segment selection click: with Shift, the range from the anchor joins the
/// selection; otherwise the segment toggles.
fn select(
    selected: &mut HashSet<String>,
    anchor: Option<&str>,
    order: &[String],
    target: &str,
    range: bool,
) {
    let position = |id: &str| order.iter().position(|candidate| candidate == id);
    if range && let (Some(from), Some(to)) = (anchor.and_then(position), position(target)) {
        selected.extend(order[from.min(to)..=from.max(to)].iter().cloned());
        return;
    }
    if !selected.remove(target) {
        selected.insert(target.to_owned());
    }
}

/// Shipping's ⌘⇧↑ / ⌘⇧↓: everything from the first segment to the anchor, or from the anchor
/// to the last.
fn extend(order: &[String], anchor: &str, up: bool) -> Option<HashSet<String>> {
    let index = order.iter().position(|id| id == anchor)?;
    let range = if up {
        &order[..=index]
    } else {
        &order[index..]
    };
    Some(range.iter().cloned().collect())
}

/// Shipping's `getTranscriptMergeTarget`: two or more adjacent selected segments of one stored
/// transcript and channel merge into the first, which needs a known speaker. Returns that
/// segment and its transcript.
fn merge_target<'a>(
    rows: &'a [Row],
    selected: &HashSet<String>,
    transcripts: &HashMap<String, Arc<str>>,
) -> Option<(&'a Row, Arc<str>)> {
    let indexes: Vec<usize> = (0..rows.len())
        .filter(|index| selected.contains(&rows[*index].id))
        .collect();
    if indexes.len() < 2
        || indexes.len() != selected.len()
        || indexes.windows(2).any(|pair| pair[1] != pair[0] + 1)
    {
        return None;
    }
    let transcript = |row: &Row| {
        row.words
            .iter()
            .find_map(|word| word.id.as_ref())
            .and_then(|id| transcripts.get(id))
            .cloned()
    };
    let first = &rows[indexes[0]];
    let target = transcript(first)?;
    if first.key.speaker_human_id.is_none() && first.key.speaker_index.is_none() {
        return None;
    }
    indexes
        .iter()
        .map(|index| &rows[*index])
        .all(|row| {
            transcript(row).as_ref() == Some(&target) && row.key.channel == first.key.channel
        })
        .then_some((first, target))
}

/// Shipping's `MultiSelectionBar` and its handlers.
impl TranscriptView {
    fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.is_selection())
        {
            self.picker = None;
        }
    }

    fn merge_rows(&self, live: Option<&LiveMeeting>) -> Vec<Row> {
        let live_transcript = live.and(self.latest_transcript.as_ref());
        merge(
            &self.segments,
            live.map(|live| &live.segments[..]).unwrap_or(&[]),
            &self.word_transcripts,
            live_transcript,
            Some(&self.self_identity),
            self.speaker_context.as_ref(),
            self.latest_started_at,
            self.sole_remote.as_ref(),
        )
    }

    fn rows(&self, cx: &App) -> Vec<Row> {
        let live = self.live(cx);
        self.merge_rows(live.as_ref())
    }

    /// The speaker name the screen shows for `row`; the user's own turns read "<Name> (you)".
    fn row_label(&self, row: &Row, cx: &App) -> SharedString {
        if row.is_self {
            speaker::self_display_label(self.self_identity.name.as_deref(), cx).into()
        } else {
            row.label.clone()
        }
    }

    fn change_selected_speaker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let selected: Vec<&Row> = rows
            .iter()
            .filter(|row| self.selected.contains(&row.id))
            .collect();
        let targets = speakers::Target::selection(&selected, &self.word_transcripts);
        self.open_selection_picker(targets, window, cx);
    }

    fn merge_selected(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let Some((first, transcript)) = merge_target(&rows, &self.selected, &self.word_transcripts)
        else {
            return;
        };
        let word_ids: Vec<String> = rows
            .iter()
            .filter(|row| self.selected.contains(&row.id))
            .flat_map(|row| row.words.iter().filter_map(|word| word.id.clone()))
            .filter(|id| self.word_transcripts.get(id) == Some(&transcript))
            .collect();
        let word_count = word_ids.len();
        let reply = TranscriptStore(self.runtime.clone()).merge(
            transcript,
            first.key.speaker_human_id.clone(),
            first.key.speaker_index,
            word_ids,
        );
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            if result.is_ok() {
                speakers::track_assignment("merge", word_count, false);
            }
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.clear_selection(),
                    Err(error) => this.error = Some(format!("Segments not merged: {error}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Shipping's `handleDeleteSelection`: the selected words lose their text.
    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let selected: Vec<&Row> = rows
            .iter()
            .filter(|row| self.selected.contains(&row.id))
            .collect();
        let store = TranscriptStore(self.runtime.clone());
        let replies: Vec<_> = speakers::Target::selection(&selected, &self.word_transcripts)
            .iter()
            .map(|target| {
                store.edit_segment_text(
                    target.transcript().clone(),
                    target.word_ids().to_vec(),
                    String::new(),
                    HashMap::new(),
                    None,
                )
            })
            .collect();
        if replies.is_empty() {
            return;
        }
        self.deleting = true;
        cx.spawn(async move |this, cx| {
            let mut failed = false;
            for reply in replies {
                failed |= async { reply?.receive().await }.await.is_err();
            }
            let _ = this.update(cx, |this, cx| {
                this.deleting = false;
                if failed {
                    crate::application::toasts::error(
                        crate::i18n::t("Something went wrong", cx),
                        cx,
                    );
                } else {
                    this.clear_selection();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Floats above the note's chat button, like shipping's session FAB selection slot.
    fn selection_bar(
        &self,
        rows: &[Row],
        stored: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let count = rows
            .iter()
            .filter(|row| self.selected.contains(&row.id))
            .count();
        if count == 0 {
            return None;
        }
        let busy = self.deleting;
        let can_merge =
            !busy && merge_target(rows, &self.selected, &self.word_transcripts).is_some();
        let picker = self
            .picker
            .as_ref()
            .filter(|picker| picker.is_selection())
            .and_then(|_| self.speaker_picker(colors, cx));
        let icon =
            |path: &'static str, color: Hsla| svg().path(path).size(px(14.)).text_color(color);
        let action = |id: &'static str| {
            div()
                .id(id)
                .h_7()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .px_3()
                .rounded(crate::ui::theme::radius::FULL)
                .whitespace_nowrap()
                .font_weight(crate::ui::theme::MEDIUM)
        };
        let count_text = count.to_string();
        let clear_selection = crate::i18n::t_resolved("Clear selection", cx);
        let bar = div()
            .id("transcript-selection-bar")
            .occlude()
            .flex()
            .items_center()
            .gap_2()
            .p_1()
            .pl_3()
            .rounded(crate::ui::theme::radius::FULL)
            .border_1()
            .border_color(colors.border)
            .bg(colors.card)
            .shadow_lg()
            .text_xs()
            .line_height(px(16.))
            .text_color(colors.foreground)
            .child(
                div()
                    .whitespace_nowrap()
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::tf(
                        "{entryCount} selected",
                        &[("entryCount", &count_text)],
                        cx,
                    )),
            )
            .child(
                action("transcript-selection-speaker")
                    .bg(colors.primary)
                    .text_color(colors.primary_foreground)
                    .when_else(
                        busy,
                        |button| button.opacity(0.5),
                        |button| {
                            button
                                .cursor_pointer()
                                .hover(move |style| style.bg(colors.primary.opacity(0.9)))
                                .capture_any_mouse_down(cx.listener(|this, _, _, _| {
                                    this.picker_toggle = this
                                        .picker
                                        .as_ref()
                                        .is_some_and(|picker| picker.is_selection());
                                }))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if std::mem::take(&mut this.picker_toggle) {
                                        this.picker = None;
                                    } else {
                                        this.change_selected_speaker(window, cx);
                                    }
                                    cx.notify();
                                }))
                        },
                    )
                    .child(crate::i18n::t("Change speaker", cx)),
            )
            .child(
                action("transcript-selection-merge")
                    .child(icon("editor/GitMergeIcon.svg", colors.foreground))
                    .child(crate::i18n::t("Merge", cx))
                    .when_else(
                        can_merge,
                        |button| {
                            button
                                .cursor_pointer()
                                .hover(move |style| style.bg(colors.accent))
                                .on_click(cx.listener(|this, _, _, cx| this.merge_selected(cx)))
                        },
                        |button| button.opacity(0.5),
                    ),
            )
            .when(self.edit_mode && stored, |bar| {
                bar.child(
                    action("transcript-selection-delete")
                        .text_color(colors.destructive)
                        .child(icon("editor/TrashIcon.svg", colors.destructive))
                        .child(crate::i18n::t("Delete", cx))
                        .when_else(
                            busy,
                            |button| button.opacity(0.5),
                            |button| {
                                button
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(colors.destructive.opacity(0.1)))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.delete_selected(cx)),
                                    )
                            },
                        ),
                )
            })
            .child(
                div()
                    .id("transcript-selection-clear")
                    .a11y_button(clear_selection.text)
                    .a11y_language(clear_selection.locale)
                    .size_7()
                    .rounded(crate::ui::theme::radius::FULL)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("editor/XIcon.svg", colors.foreground))
                    .when(!busy, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(colors.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_selection();
                                cx.notify();
                            }))
                    }),
            );
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(60.))
                .flex()
                .justify_center()
                .child(div().relative().child(bar).children(picker.map(|picker| {
                    div()
                        .absolute()
                        .bottom_full()
                        .left_0()
                        .right_0()
                        .pb_2()
                        .flex()
                        .justify_center()
                        .child(gpui::deferred(picker).with_priority(1))
                })))
                .into_any_element(),
        )
    }
}

/// Shipping's transcript search (`getTranscriptWordMatches`): each match belongs to a word,
/// whose matching text shows on `bg-yellow-500` when current and `bg-yellow-200/50` otherwise.
impl TranscriptView {
    pub fn find(&mut self, query: &str, options: FindOptions, cx: &mut Context<Self>) {
        let query = query.trim();
        self.find = (!query.is_empty()).then(|| (query.to_owned(), options, 0));
        self.reveal_found(cx);
        cx.notify();
    }

    pub fn find_status(&self, cx: &App) -> (usize, usize) {
        let count = self.found(cx).len();
        let active = self.find.as_ref().map_or(0, |find| find.2);
        (active.min(count.saturating_sub(1)), count)
    }

    pub fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.found(cx).len();
        if let Some(find) = &mut self.find
            && count > 0
        {
            find.2 = (find.2.min(count - 1) + if forward { 1 } else { count - 1 }) % count;
            self.reveal_found(cx);
            cx.notify();
        }
    }

    /// Each match's row and word, in transcript order.
    fn found(&self, cx: &App) -> Vec<(usize, usize)> {
        let Some((query, options, _)) = &self.find else {
            return Vec::new();
        };
        let rows = self.rows(cx);
        let words: Vec<(usize, usize, &str)> = rows
            .iter()
            .enumerate()
            .flat_map(|(row, segment)| {
                segment
                    .words
                    .iter()
                    .enumerate()
                    .map(move |(word, value)| (row, word, value.text.trim()))
            })
            .collect();
        let texts: Vec<&str> = words.iter().map(|(_, _, text)| *text).collect();
        super::find::transcript_matches(&texts, query, *options)
            .into_iter()
            .map(|index| (words[index].0, words[index].1))
            .collect()
    }

    fn has_detached_drafts(&self) -> bool {
        self.editors
            .values()
            .any(|editor| editor.source_conflict == Some(SourceConflict::Removed))
    }

    fn detached_drafts_panel(&self, colors: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut detached_drafts: Vec<(String, String)> = self
            .editors
            .iter()
            .filter(|(_, editor)| editor.source_conflict == Some(SourceConflict::Removed))
            .map(|(id, editor)| (id.clone(), editor.input.read(cx).buffer.text.clone()))
            .collect();
        if detached_drafts.is_empty() {
            return None;
        }
        detached_drafts.sort_by(|a, b| a.0.cmp(&b.0));
        Some(
            div()
                .debug_selector(|| "transcript-detached-recovery".into())
                .px_2()
                .pb_2()
                .flex()
                .flex_col()
                .gap_2()
                .children(detached_drafts.into_iter().enumerate().map(
                    |(index, (detached_id, draft_text))| {
                        let copy_text = draft_text.clone();
                        div()
                            .px_3()
                            .py_2()
                            .rounded(crate::ui::theme::radius::MD)
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.muted.opacity(0.6))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child("Segment changed elsewhere; draft kept for recovery:"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(colors.foreground)
                                    .child(draft_text),
                            )
                            .child(
                                div()
                                    .pt_1()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .child(
                                        div()
                                            .id(("transcript-detached-copy", index))
                                            .debug_selector(move || {
                                                format!("transcript-detached-copy-{index}")
                                            })
                                            .px_2()
                                            .py(px(2.))
                                            .rounded(crate::ui::theme::radius::SM)
                                            .border_1()
                                            .border_color(colors.border)
                                            .bg(colors.background)
                                            .text_color(colors.foreground)
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_text.clone(),
                                                ));
                                                crate::application::toasts::success(
                                                    "Draft copied to clipboard",
                                                    cx,
                                                );
                                            }))
                                            .child("Copy draft"),
                                    )
                                    .child(
                                        div()
                                            .id(("transcript-detached-dismiss", index))
                                            .debug_selector(move || {
                                                format!("transcript-detached-dismiss-{index}")
                                            })
                                            .px_2()
                                            .py(px(2.))
                                            .rounded(crate::ui::theme::radius::SM)
                                            .border_1()
                                            .border_color(colors.border)
                                            .bg(colors.background)
                                            .text_color(colors.muted_foreground)
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.discard_editor_draft(&detached_id, cx);
                                            }))
                                            .child("Dismiss"),
                                    ),
                            )
                    },
                ))
                .into_any_element(),
        )
    }

    fn reveal_found(&mut self, cx: &App) {
        let active = self.find.as_ref().map_or(0, |find| find.2);
        if let Some((row, _)) = self.found(cx).get(active)
            && self.scroll.scroll_to_item(
                row + usize::from(self.error.is_some()) + usize::from(self.has_detached_drafts()),
            )
        {
            self.user_scrolled_away = true;
        }
    }

    /// Lays the find highlights for row `index` over its other highlights.
    fn found_highlights(
        &self,
        index: usize,
        row: &Row,
        ranges: &[Range<usize>],
        text: &str,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let Some((query, options, _)) = &self.find else {
            return highlights;
        };
        let found: Vec<_> = ranges
            .iter()
            .enumerate()
            .take(row.words.len())
            .flat_map(|(word, range)| {
                let style = HighlightStyle {
                    background_color: Some(super::find::transcript_match_color(
                        self.found_word == Some((index, word)),
                    )),
                    ..Default::default()
                };
                super::find::highlight_ranges(&text[range.clone()], query, *options)
                    .into_iter()
                    .map(move |found| (range.start + found.start..range.start + found.end, style))
            })
            .collect();
        if found.is_empty() {
            return highlights;
        }
        gpui::combine_highlights(highlights, found.clone())
            .map(|(range, mut style)| {
                if let Some((_, found)) = found
                    .iter()
                    .find(|(found, _)| found.start <= range.start && range.end <= found.end)
                {
                    style.background_color = found.background_color;
                }
                (range, style)
            })
            .collect()
    }
}
impl Render for TranscriptView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.found_word = self.find.as_ref().and_then(|find| {
            let found = self.found(cx);
            found
                .get(find.2.min(found.len().saturating_sub(1)))
                .copied()
        });
        let colors = theme(window);
        let dark = colors.background.l < 0.5;
        let live = self.live(cx);
        if !self.loaded && self.error.is_none() {
            return div().id("note-transcript").size_full();
        }
        let has_words = self
            .segments
            .iter()
            .any(|segment| !segment.words.is_empty());
        let has_active_empty_editors = self.edit_mode
            && live.is_none()
            && self
                .editors
                .values()
                .any(|editor| editor.source_conflict.is_none() && editor.unsaved(cx));
        let job = self.uploads.read(cx).job(&self.session).cloned();
        let screen = screen(
            job.as_ref(),
            live.as_ref(),
            has_words || has_active_empty_editors,
            self.audio.is_some(),
        );
        if !matches!(screen, Screen::Ready) {
            self.text_selection.reset();
            self.word_layouts.clear();
            self.pending_seek = None;
        }
        let transcript_label = crate::i18n::t_resolved("Transcript", cx);
        let frame = div()
            .id("note-transcript")
            .a11y_group(gpui::Role::List, transcript_label.text)
            .a11y_language(transcript_label.locale)
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down));
        let on_device = live.as_ref().and_then(|l| l.substituted).map(|setup| {
            div()
                .pt_4()
                .debug_selector(|| "transcript-on-device".into())
                .child(paused_notice(colors, on_device_notice(setup, cx).into()))
        });
        let frame = match screen {
            Screen::Ready => {
                let paused = live.as_ref().and_then(|live| live.paused.clone());
                let mut rows = self.merge_rows(live.as_ref());
                // Shipping edits and seeks only once the meeting is over.
                let editing = self.edit_mode && live.is_none();
                if editing {
                    let mut missing_active: Vec<Row> = self
                        .editors
                        .iter()
                        .filter(|(id, editor)| {
                            editor.source_conflict.is_none()
                                && editor.unsaved(cx)
                                && !rows.iter().any(|row| row.id == **id)
                        })
                        .map(|(id, editor)| Row {
                            id: id.clone(),
                            transcript: Some(editor.transcript.clone()),
                            key: editor.key.clone(),
                            label: editor.label.clone(),
                            is_self: editor.is_self,
                            start_ms: editor.source_words.first().map_or(0, |word| word.start_ms),
                            words: Vec::new(),
                            text: editor.input.read(cx).buffer.text.clone(),
                        })
                        .collect();
                    missing_active
                        .sort_by(|a, b| a.start_ms.cmp(&b.start_ms).then_with(|| a.id.cmp(&b.id)));
                    for row in missing_active {
                        let insert_at = rows
                            .iter()
                            .position(|existing| existing.start_ms > row.start_ms)
                            .unwrap_or(rows.len());
                        rows.insert(insert_at, row);
                    }
                }
                self.order = rows.iter().map(|row| row.id.clone()).collect();
                let audio = self.audio.is_some() && live.is_none();
                self.word_layouts.clear();
                if editing {
                    self.text_selection.reset();
                } else {
                    self.text_selection.prepare_render();
                }
                let selection_render = self.text_selection.render();
                // Shipping's Space shortcut listens on the document: with nothing more specific
                // focused, the transcript takes the keyboard.
                if !editing
                    && self.picker.is_none()
                    && !self.focus.is_focused(window)
                    && self.focus.within_focused(window, cx)
                {
                    let focus = self.focus.clone();
                    window.defer(cx, move |window, cx| focus.focus(window, cx));
                }
                let live_transcript = live.as_ref().and_then(|_| self.latest_transcript.clone());
                let mut children = Vec::with_capacity(rows.len());
                for (index, row) in rows.iter().enumerate() {
                    let editor = if editing {
                        self.editor(row, window, cx)
                    } else {
                        None
                    };
                    let selected = self.selected.contains(&row.id);
                    let header = self.segment_header(
                        index,
                        row,
                        live_transcript.as_ref(),
                        editing,
                        selected,
                        dark,
                        colors,
                        cx,
                    );
                    let split = editing
                        .then(|| {
                            self.picker
                                .as_ref()
                                .filter(|picker| picker.is_split_for(&row.id))
                                .and_then(|picker| picker.split_target())
                                .cloned()
                        })
                        .flatten();
                    let body = div()
                        .mt(px(6.))
                        .text_sm()
                        .line_height(px(22.75))
                        .text_color(colors.foreground);
                    let body = if let Some(split) = split {
                        body.child(self.split_preview(index, &split, colors, cx))
                            .into_any_element()
                    } else if let Some(input) = editor {
                        let id = row.id.clone();
                        let input_for_key = input.clone();
                        body.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .capture_key_down(cx.listener(
                                move |this, event: &KeyDownEvent, window, cx| {
                                    let modifiers = event.keystroke.modifiers;
                                    if event.keystroke.key == "enter"
                                        && !modifiers.shift
                                        && !modifiers.alt
                                        && !modifiers.control
                                        && !modifiers.platform
                                        && !modifiers.function
                                        && input_for_key.focus_handle(cx).is_focused(window)
                                        && input_for_key.read(cx).buffer.marked.is_none()
                                    {
                                        cx.stop_propagation();
                                        if !event.is_held {
                                            this.begin_split(&id, window, cx);
                                        }
                                    }
                                },
                            ))
                            .child(input)
                            .into_any_element()
                    } else {
                        body.child(self.words(index, row, audio, colors, &selection_render))
                            .into_any_element()
                    };
                    let conflict_bar = self
                        .editors
                        .get(&row.id)
                        .filter(|editor| editor.source_conflict == Some(SourceConflict::Changed))
                        .map(|editor| {
                            let latest_id = row.id.clone();
                            let keep_id = row.id.clone();
                            let hidden_draft =
                                (!editing).then(|| editor.input.read(cx).buffer.text.clone());
                            let can_keep = live.is_none();
                            div()
                                .debug_selector(move || format!("transcript-conflict-bar-{index}"))
                                .mt_2()
                                .px_2()
                                .py(px(6.))
                                .rounded(crate::ui::theme::radius::MD)
                                .border_1()
                                .border_color(colors.border)
                                .bg(colors.muted.opacity(0.6))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .when_some(hidden_draft, |bar, draft| {
                                    bar.child(
                                        div()
                                            .text_sm()
                                            .text_color(colors.foreground)
                                            .child(draft),
                                    )
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            "Updated elsewhere — review before saving or splitting.",
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .id(("transcript-conflict-latest", index))
                                                        .debug_selector(move || {
                                                            format!(
                                                                "transcript-conflict-latest-{index}"
                                                            )
                                                        })
                                                        .px_2()
                                                        .py(px(2.))
                                                        .rounded(crate::ui::theme::radius::SM)
                                                        .border_1()
                                                        .border_color(colors.border)
                                                        .bg(colors.background)
                                                        .text_color(colors.foreground)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.discard_editor_draft(
                                                                    &latest_id, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Use latest"),
                                                )
                                                .when(can_keep, |actions| {
                                                    actions.child(
                                                        div()
                                                            .id(("transcript-conflict-keep", index))
                                                            .debug_selector(move || {
                                                                format!(
                                                                    "transcript-conflict-keep-{index}"
                                                                )
                                                            })
                                                            .px_2()
                                                            .py(px(2.))
                                                            .rounded(crate::ui::theme::radius::SM)
                                                            .bg(colors.primary)
                                                            .text_color(colors.primary_foreground)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.reconcile_editor(
                                                                        &keep_id, cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Keep draft"),
                                                    )
                                                }),
                                        ),
                                )
                                .into_any_element()
                        });
                    let id = row.id.clone();
                    let spoken = format!("{}: {}", self.row_label(row, cx), row.text);
                    children.push(
                        div()
                            .when(index > 0, |view| view.pt_4())
                            .child(
                                div()
                                    .id(("segment", index))
                                    .role(gpui::Role::ListItem)
                                    .aria_label(spoken)
                                    .aria_selected(selected)
                                    .relative()
                                    .px_2()
                                    .rounded(crate::ui::theme::radius::MD)
                                    .when(editing, |view| view.cursor_pointer())
                                    .when(selected, |view| {
                                        view.bg(colors.primary.opacity(0.1)).child(
                                            div()
                                                .absolute()
                                                .inset_0()
                                                .rounded(crate::ui::theme::radius::MD)
                                                .border_1()
                                                .border_color(colors.primary.opacity(0.3)),
                                        )
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                this.click_segment(&id, event, window, cx)
                                            },
                                        ),
                                    )
                                    .child(header)
                                    .child(body)
                                    .children(conflict_bar),
                            )
                            .into_any_element(),
                    );
                }
                let detached_panel = self.detached_drafts_panel(colors, cx);
                let is_live = live.is_some();
                self.sync_live_anchor(is_live);
                self.scroll.sync_render(is_live);
                frame
                    .on_mouse_move(cx.listener(Self::transcript_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::transcript_mouse_up))
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.text_selection.finish_drag();
                            this.text_selection.clear_pending_click();
                            this.pending_seek = None;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .id("note-transcript-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(self.scroll.handle())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::transcript_mouse_down),
                            )
                            .when(!self.edit_mode, |view| {
                                view.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                        this.focus.focus(window, cx);
                                        this.tab_menu = None;
                                        this.open_text_menu(event.position, window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                            })
                            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                                let delta_y = BottomAnchor::vertical_delta(event, window);
                                let changed = this.scroll.on_scroll(event, window);
                                if delta_y > px(0.) && this.scroll.handle().max_offset().y > px(0.)
                                {
                                    this.user_scrolled_away = true;
                                } else if this.scroll.is_pinned() {
                                    this.user_scrolled_away = false;
                                }
                                if changed {
                                    cx.notify();
                                }
                            }))
                            .px_1()
                            .pt_2()
                            .pb(px(80.))
                            .when_some(self.error.clone(), |view, error| {
                                view.child(
                                    div()
                                        .px_2()
                                        .text_sm()
                                        .text_color(colors.muted_foreground)
                                        .child(format!("Transcript unavailable: {error}")),
                                )
                            })
                            .children(detached_panel)
                            .children(children)
                            .when_some(paused, |view, message| {
                                view.child(div().pt_8().child(paused_notice(colors, message)))
                            })
                            .children(on_device)
                            .child(
                                div()
                                    .id("note-transcript-scroll-anchor")
                                    .h(px(1.))
                                    .flex_shrink_0(),
                            ),
                    )
                    .child(self.text_selection.paint_boundary())
                    .children(self.scroll_controls(colors, cx))
                    .children(self.selection_bar(&rows, live.is_none(), colors, cx))
            }
            other => {
                let status_view: AnyElement = match other {
                    Screen::RunningBatch { phase, percentage } => {
                        let stop = (phase == Phase::Transcribing).then(|| {
                            button(
                                "transcript-stop",
                                colors,
                                crate::i18n::t("Stop transcription", cx),
                                Some(("meeting/SquareIcon.svg", 12.)),
                                false,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                let session = this.session.clone();
                                this.uploads
                                    .update(cx, |uploads, cx| uploads.stop(&session, cx));
                            }))
                        });
                        batching(colors, phase, percentage, stop, cx).into_any_element()
                    }
                    Screen::Listening { finalizing } => if finalizing {
                        status(
                            colors,
                            // Shipping's spinner is an inline-block, so the line adds its descent below.
                            div()
                                .pb(px(6.5))
                                .child(spinner(
                                    "transcript-finalizing",
                                    36.,
                                    colors.muted_foreground,
                                ))
                                .into_any_element(),
                            "Finalizing transcript...",
                            "Transcript is still being written.",
                        )
                    } else {
                        let listening = crate::i18n::t_resolved("Listening…", cx);
                        let title = if listening.locale == crate::i18n::SOURCE_LOCALE {
                            "Listening..."
                        } else {
                            crate::i18n::t("Listening…", cx)
                        };
                        status(
                            colors,
                            waveform(colors),
                            title,
                            "Transcript will appear here when the first segment arrives.",
                        )
                    }
                    .children(on_device)
                    .into_any_element(),
                    Screen::Batch {
                        requested_live: true,
                    } => div()
                        .size_full()
                        .min_h(px(400.))
                        .pt_2()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .when_some(live.and_then(|live| live.paused), |view, message| {
                            view.child(paused_notice(colors, message))
                        })
                        .children(on_device)
                        .into_any_element(),
                    Screen::Batch {
                        requested_live: false,
                    } => status(
                        colors,
                        dancing_sticks(
                            "transcript-batch",
                            live.map(|live| live.amplitude).unwrap_or_default(),
                            rgb(0xa3a3a3).into(),
                            (80., 36.),
                            (3., 3.),
                        )
                        .into_any_element(),
                        "Batch transcription mode",
                        "Recording continues. Your transcript will be generated after you stop.",
                    )
                    .children(on_device)
                    .into_any_element(),
                    Screen::SetupRequired(setup) => status(
                        colors,
                        dancing_sticks(
                            "transcript-setup-required",
                            live.map(|live| live.amplitude).unwrap_or_default(),
                            rgb(0xa3a3a3).into(),
                            (80., 36.),
                            (3., 3.),
                        )
                        .into_any_element(),
                        crate::i18n::t("Recording without a transcript", cx),
                        // Settings can't open while recording, so the fix waits for the note.
                        setup.saved_audio_message(cx),
                    )
                    .into_any_element(),
                    Screen::Empty {
                        audio: _,
                        error: Some(error),
                    } => status(
                        colors,
                        svg()
                            .path("meeting/AlertCircleIcon.svg")
                            .size(px(36.))
                            .text_color(colors.muted_foreground)
                            .into_any_element(),
                        crate::i18n::t("Transcription failed", cx),
                        error,
                    )
                    .child(
                        div()
                            .mt_6()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(self.retranscribe_button(colors, cx))
                            .child(self.settings_button(colors, cx)),
                    )
                    .into_any_element(),
                    Screen::Empty { audio, error: None } => status(
                        colors,
                        waveform(colors),
                        if audio {
                            crate::i18n::t("Recording without a transcript", cx)
                        } else {
                            crate::i18n::t("No transcript available", cx)
                        },
                        if audio {
                            crate::i18n::t(
                                "Transcribe this audio, or upload a transcript file.",
                                cx,
                            )
                        } else {
                            crate::i18n::t(
                                "Upload audio or a transcript file to populate this note.",
                                cx,
                            )
                        },
                    )
                    .child(
                        div()
                            .mt_6()
                            .flex()
                            .items_center()
                            .gap_2()
                            .map(|row| {
                                if audio {
                                    row.child(self.transcribe_now_button(colors, cx))
                                        .child(self.settings_button(colors, cx))
                                } else {
                                    row.child(
                                        button(
                                            "transcript-upload-audio",
                                            colors,
                                            crate::i18n::t("Upload audio", cx),
                                            None,
                                            false,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                let (runtime, session) =
                                                    (this.runtime.clone(), this.session.clone());
                                                this.uploads.update(cx, |uploads, cx| {
                                                    uploads.upload_audio(&runtime, session, cx)
                                                });
                                            }),
                                        ),
                                    )
                                }
                            })
                            .child(
                                button(
                                    "transcript-upload-transcript",
                                    colors,
                                    crate::i18n::t("Upload transcript", cx),
                                    None,
                                    false,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        let (runtime, session) =
                                            (this.runtime.clone(), this.session.clone());
                                        this.uploads.update(cx, |uploads, cx| {
                                            uploads.upload_transcript(&runtime, session, cx)
                                        });
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
                    Screen::Ready => unreachable!(),
                };
                if let Some(detached) = self.detached_drafts_panel(colors, cx) {
                    frame.child(
                        div()
                            .id("note-transcript-recovery-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .px_1()
                            .pt_2()
                            .when_some(self.error.clone(), |view, error| {
                                view.child(
                                    div()
                                        .px_2()
                                        .pb_2()
                                        .text_sm()
                                        .text_color(colors.muted_foreground)
                                        .child(format!("Transcript unavailable: {error}")),
                                )
                            })
                            .child(detached)
                            .child(div().flex_1().min_h_0().child(status_view)),
                    )
                } else {
                    frame.child(status_view)
                }
            }
        };
        let menu = self
            .tab_menu
            .map(|position| self.tab_menu_view(position, colors, cx));
        let text_menu = self
            .text_menu
            .map(|position| self.text_menu_view(position, colors, cx));
        frame.children(menu).children(text_menu)
    }
}

impl TranscriptView {
    /// Shipping's `SegmentHeader`: the select circle while editing, then the speaker label,
    /// which opens the speaker picker.
    #[allow(clippy::too_many_arguments)]
    fn segment_header(
        &self,
        index: usize,
        row: &Row,
        live_transcript: Option<&Arc<str>>,
        editing: bool,
        selected: bool,
        dark: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = segment_color(&row.key, dark);
        let open = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.is_segment_header(&row.id));
        let targets = speakers::Target::for_row(row, &self.word_transcripts, live_transcript);
        let label = self.row_label(row, cx);
        div()
            .relative()
            .py_1()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .line_height(px(16.))
            .font_weight(FontWeight::LIGHT)
            .when(editing, |header| {
                header.child(
                    div()
                        .size_4()
                        .rounded(crate::ui::theme::radius::FULL)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .map(|circle| {
                            if selected {
                                circle
                                    .border_color(colors.primary)
                                    .bg(colors.primary)
                                    .child(
                                        svg()
                                            .path("editor/CheckIcon.svg")
                                            .size(px(10.))
                                            .text_color(colors.primary_foreground),
                                    )
                            } else {
                                circle.border_color(colors.muted_foreground.opacity(0.4))
                            }
                        }),
                )
            })
            .child(
                div()
                    .relative()
                    // Shipping's selection ignores clicks on the speaker label and its picker.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .id(("speaker", index))
                            .a11y_button(format!("Speaker: {label}"))
                            .aria_expanded(open)
                            .my(px(-2.))
                            .py(px(2.))
                            .pr_2()
                            .cursor_pointer()
                            .text_color(color)
                            .when(open, |label| label.underline())
                            .hover(|style| style.underline())
                            .when(!targets.is_empty(), |label| {
                                let segment = row.id.clone();
                                label.on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_picker(segment.clone(), targets.clone(), window, cx)
                                }))
                            })
                            .child(label),
                    )
                    .when(open, |view| {
                        view.children(self.speaker_picker(colors, cx).map(|picker| {
                            div().absolute().top(px(-2.)).left_full().child(
                                gpui::deferred(gpui::anchored().snap_to_window().child(picker))
                                    .with_priority(1),
                            )
                        }))
                    }),
            )
            .into_any_element()
    }

    /// Write-mode split preview: separates the text before, inside, and after the target split
    /// range and anchors the speaker picker directly to the newly isolated block.
    fn split_preview(
        &self,
        index: usize,
        split: &speakers::SplitTarget,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let before = normalize(&split.text[..split.range.start]);
        let target = normalize(&split.text[split.range.clone()]);
        let after = normalize(&split.text[split.range.end..]);
        let has_before = !before.is_empty();
        let picker = self.speaker_picker(colors, cx);
        div()
            .id(("transcript-split-preview", index))
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(has_before, |view| view.child(div().child(before)))
            .child(
                div()
                    .relative()
                    .when(has_before, |block| block.mt_4())
                    .child(
                        div()
                            .id(("transcript-split-target", index))
                            .px_2()
                            .py_1()
                            .rounded(crate::ui::theme::radius::MD)
                            .bg(colors.primary.opacity(0.08))
                            .border_1()
                            .border_color(colors.primary.opacity(0.25))
                            .child(target),
                    )
                    .children(picker.map(|picker| {
                        div().absolute().top_full().left_0().pt_1().child(
                            gpui::deferred(gpui::anchored().snap_to_window().child(picker))
                                .with_priority(1),
                        )
                    })),
            )
            .when(!after.is_empty(), |view| {
                view.child(div().mt_4().child(after))
            })
            .into_any_element()
    }

    /// The segment's words; with audio, each seeks playback on single click without drag.
    fn words(
        &mut self,
        index: usize,
        row: &Row,
        audio: bool,
        colors: Theme,
        selection: &SelectionRender,
    ) -> AnyElement {
        let hovered = self
            .hovered
            .filter(|(row, _)| audio && *row == index)
            .map(|(_, word)| word);
        let current = self.playing_ms.filter(|_| audio);
        let dark = colors.background.l < 0.5;
        let (text, highlights, ranges) = row_text(row, current, hovered, dark, colors.accent);
        let highlights = self.found_highlights(index, row, &ranges, &text, highlights);
        let key = SharedString::from(format!("transcript-seg-{index}:{}", row.id));
        if audio && !ranges.is_empty() {
            let words = ranges
                .into_iter()
                .zip(row.words.iter())
                .map(|(range, word)| (range, word.start_ms, seekable(word)))
                .collect();
            self.word_layouts.insert(
                key.clone(),
                SegmentWords {
                    row_index: index,
                    words,
                },
            );
        }
        let shared = SharedString::from(text);
        let styled = StyledText::new(shared.clone()).with_highlights(highlights);
        selectable_text::element(key, shared, styled, Some(selection), None, Vec::new())
    }

    fn word_at(&self, position: Point<Pixels>, window: &Window) -> Option<(usize, usize, i64)> {
        let (key, byte) = self.text_selection.glyph_at(position, window)?;
        let segment = self.word_layouts.get(&key)?;
        segment
            .words
            .iter()
            .enumerate()
            .find(|(_, (range, _, can_seek))| *can_seek && range.contains(&byte))
            .map(|(word_index, (_, start_ms, _))| (segment.row_index, word_index, *start_ms))
    }

    fn transcript_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit_mode {
            return;
        }
        let modifiers = event.modifiers;
        if modifiers.shift || modifiers.platform || modifiers.control {
            return;
        }
        self.focus.focus(window, cx);
        if !self.selected.is_empty() {
            self.clear_selection();
        }
        let hit = self
            .text_selection
            .press(event.position, event.click_count, false, window);
        self.pending_seek =
            if hit && event.click_count == 1 && self.audio.is_some() && self.live(cx).is_none() {
                self.word_at(event.position, window)
            } else {
                None
            };
        cx.notify();
    }

    fn transcript_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit_mode {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            let mut changed = false;
            if self.text_selection.is_dragging() {
                self.text_selection.finish_drag();
                self.pending_seek = None;
                changed = true;
            }
            let hovered = if self.audio.is_some() && self.live(cx).is_none() {
                self.word_at(event.position, window)
                    .map(|(row, word, _)| (row, word))
            } else {
                None
            };
            if self.hovered != hovered {
                self.hovered = hovered;
                changed = true;
            }
            if changed {
                cx.notify();
            }
        } else if self.text_selection.drag(event.position, window) {
            self.pending_seek = None;
            self.hovered = None;
            cx.notify();
        }
    }

    fn transcript_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dragged = self.text_selection.finish_drag();
        let pending = self.pending_seek.take();
        let modifiers = window.modifiers();
        let modified = modifiers.shift || modifiers.platform || modifiers.control;
        if !dragged
            && !modified
            && !self.edit_mode
            && let Some((row, word, start_ms)) = pending
            && self
                .word_at(event.position, window)
                .is_some_and(|(r, w, _)| r == row && w == word)
        {
            self.text_selection
                .schedule_activation(cx, move |this, cx| {
                    if !this.edit_mode && this.audio.is_some() && this.live(cx).is_none() {
                        this.seek(start_ms, cx);
                    }
                });
        }
        cx.notify();
    }

    fn transcribe_now_button(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        button(
            "transcript-transcribe-now",
            colors,
            crate::i18n::t("Transcribe now", cx),
            Some(("meeting/RefreshIcon.svg", 16.)),
            true,
        )
        .on_click(cx.listener(|this, _, _, cx| this.tab_action(TabAction::Retranscribe, cx)))
    }

    fn settings_button(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        button(
            "transcript-transcription-settings",
            colors,
            crate::i18n::t("Open Settings", cx),
            None,
            false,
        )
        .on_click(cx.listener(|_, _, _, cx| cx.emit(TranscriptEvent::OpenTranscriptionSettings)))
    }

    fn retranscribe_button(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        button(
            "transcript-retranscribe",
            colors,
            crate::i18n::t("Re-transcribe", cx),
            Some(("meeting/RefreshIcon.svg", 16.)),
            true,
        )
        .on_click(cx.listener(|this, _, _, cx| this.tab_action(TabAction::Retranscribe, cx)))
    }

    fn click_segment(
        &mut self,
        id: &str,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Clicks on segment editors and the speaker picker never reach here.
        self.focus.focus(window, cx);
        let modifiers = event.modifiers;
        let modified = modifiers.shift || modifiers.platform || modifiers.control;
        if !self.edit_mode && !modified {
            if !self.selected.is_empty() {
                self.clear_selection();
                cx.notify();
            }
            // Let plain clicks in reading mode bubble to start drag selection or word seek.
            return;
        }
        self.text_selection.clear();
        self.pending_seek = None;
        select(
            &mut self.selected,
            self.anchor.as_deref(),
            &self.order,
            id,
            modifiers.shift,
        );
        self.anchor = Some(id.to_owned());
        cx.stop_propagation();
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if keystroke.key == "escape" && (self.tab_menu.is_some() || self.text_menu.is_some()) {
            self.tab_menu = None;
            self.text_menu = None;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Keys typed into a segment editor or the speaker search stay there.
        if !self.focus.is_focused(window) {
            return;
        }
        let secondary = modifiers.secondary(cx);
        match keystroke.key.as_str() {
            "c" if secondary && !modifiers.shift && !modifiers.alt && !self.edit_mode => {
                if let Some(text) = self.text_selection.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    cx.stop_propagation();
                }
            }
            "a" if secondary && !modifiers.shift && !modifiers.alt && !self.edit_mode => {
                if self.text_selection.select_all() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "space" if !modifiers.modified() && !self.edit_mode => {
                self.toggle_playback(cx);
                cx.stop_propagation();
            }
            "escape" if !modifiers.modified() => {
                let cleared_text = self.text_selection.clear();
                let cleared_segments = !self.selected.is_empty();
                if cleared_segments {
                    self.clear_selection();
                }
                if cleared_text || cleared_segments {
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "up" | "down" if modifiers.shift && secondary && !self.selected.is_empty() => {
                if let Some(selected) = self
                    .anchor
                    .as_deref()
                    .and_then(|anchor| extend(&self.order, anchor, keystroke.key == "up"))
                {
                    self.selected = selected;
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// Shipping's Space: pause while playing, otherwise play this note's recording.
    fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        let (Some(audio), Some(services)) =
            (self.audio.clone(), cx.try_global::<MeetingServices>())
        else {
            return;
        };
        if self.live(cx).is_some() {
            return;
        }
        let playback = services.playback.clone();
        let snapshot = playback.snapshot();
        if snapshot.path.as_ref() != Some(&audio) {
            let _ = playback.send(Command::Open(audio));
            let _ = playback.send(Command::Play);
            return;
        }
        let _ = playback.send(match snapshot.state() {
            State::Playing => Command::Pause,
            State::Paused | State::Stopped => Command::Play,
        });
    }

    /// Opens shipping's Transcript tab context menu (`HeaderViewTranscriptActive`).
    pub fn open_tab_menu(
        &mut self,
        position: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.tab_menu_items(cx);
        let items: Vec<_> = rows
            .iter()
            .map(|(action, label, disabled)| {
                resource_list::MenuItem::new(tab_menu_label(*action, label, cx).text)
                    .disabled(*disabled)
            })
            .collect();
        if !resource_list::native_context_menu(
            position,
            &items,
            window,
            cx,
            move |this, index, _, cx| {
                if let Some((action, ..)) = rows.get(index) {
                    this.choose_tab_action(*action, cx);
                }
            },
        ) {
            self.tab_menu = Some(position);
        }
        cx.notify();
    }

    fn tab_menu_items(&self, cx: &App) -> Vec<(TabAction, &'static str, bool)> {
        // Shipping offers listening and re-transcription only while the session is inactive
        // (listening also while a batch runs).
        let capture_active = cx
            .try_global::<MeetingServices>()
            .is_some_and(|services| services.capture.is_active(&self.session));
        let inactive = !capture_active
            && self
                .live
                .as_ref()
                .is_none_or(|live| live.read(cx).session(&self.session).is_none());
        let uploads = self.uploads.read(cx);
        let has_words = self
            .segments
            .iter()
            .any(|segment| !segment.words.is_empty());
        let mut items = vec![(TabAction::Copy, "Copy", !has_words)];
        if inactive {
            items.push((TabAction::ResumeListening, "Resume listening", false));
        }
        if self.audio.is_some() && inactive && !uploads.running(&self.session) {
            items.push((TabAction::Retranscribe, "Re-transcribe", false));
        }
        if inactive && !uploads.running(&self.session) {
            items.push((
                TabAction::ClearTranscript,
                "Clear transcript",
                !has_words || self.deleting,
            ));
        }
        if self.audio.is_some() {
            items.push((
                TabAction::DeleteRecording,
                "Delete recording",
                uploads.deleting(&self.session),
            ));
        }
        items
    }

    fn tab_menu_view(
        &self,
        position: Point<Pixels>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let items = self.tab_menu_items(cx);
        gpui::deferred(
            gpui::anchored().position(position).snap_to_window().child(
                resource_list::context_menu(colors)
                    .id("transcript-tab-menu")
                    .role(gpui::Role::Menu)
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.tab_menu = None;
                        cx.notify();
                    }))
                    .children(items.into_iter().map(|(action, label, disabled)| {
                        let resolved = tab_menu_label(action, label, cx);
                        crate::i18n::locale_scope(
                            SharedString::from(format!("transcript-tab-menu-locale:{label}")),
                            resolved.locale,
                            div()
                                .id(label)
                                .a11y_menu_item(resolved.text)
                                .a11y_disabled(disabled)
                                .h(px(30.))
                                .px_3()
                                .rounded(crate::ui::theme::radius::FULL)
                                .flex()
                                .items_center()
                                .text_sm()
                                .text_color(colors.foreground)
                                .when_else(
                                    disabled,
                                    |item| item.opacity(0.5),
                                    |item| {
                                        item.cursor_pointer()
                                            .hover(move |style| style.bg(colors.accent))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.tab_menu = None;
                                                this.tab_action(action, cx);
                                            }))
                                    },
                                )
                                .child(resolved.text),
                        )
                    })),
            ),
        )
        .with_priority(2)
        .into_any_element()
    }

    /// Copy for a selection, and Select All: each row's element id and label.
    fn text_menu_rows(copy: bool, cx: &App) -> Vec<(&'static str, &'static str)> {
        copy.then(|| ("transcript-text-copy", crate::i18n::t("Copy", cx)))
            .into_iter()
            .chain([(
                "transcript-text-select-all",
                crate::i18n::t("Select All", cx),
            )])
            .collect()
    }

    fn open_text_menu(&mut self, position: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let copy = self.text_selection.has_selection();
        let items: Vec<_> = Self::text_menu_rows(copy, cx)
            .into_iter()
            .map(|(_, label)| resource_list::MenuItem::new(label))
            .collect();
        if !resource_list::native_context_menu(
            position,
            &items,
            window,
            cx,
            move |this, index, _, cx| this.text_menu_action(copy, index, cx),
        ) {
            self.text_menu = Some(position);
        }
        cx.notify();
    }

    fn text_menu_action(&mut self, copy: bool, index: usize, cx: &mut Context<Self>) {
        self.text_menu = None;
        if copy && index == 0 {
            if let Some(text) = self.text_selection.selected_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        } else {
            self.text_selection.select_all();
        }
        cx.notify();
    }

    fn text_menu_view(
        &self,
        position: Point<Pixels>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let copy = self.text_selection.has_selection();
        let rows =
            Self::text_menu_rows(copy, cx)
                .into_iter()
                .enumerate()
                .map(|(index, (id, label))| {
                    resource_list::context_item(id, label, colors)
                        .debug_selector(move || id.into())
                        .on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.text_menu_action(copy, index, cx)
                            }),
                        )
                });
        gpui::deferred(
            gpui::anchored().position(position).snap_to_window().child(
                resource_list::context_menu(colors)
                    .id("transcript-text-menu")
                    .role(gpui::Role::Menu)
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        this.text_menu = None;
                        // Like a native menu, a click outside only dismisses it, so the
                        // selection is kept; a right-click still reopens it there.
                        if event.button == MouseButton::Left {
                            cx.stop_propagation();
                        }
                        cx.notify();
                    }))
                    .children(rows),
            ),
        )
        .with_priority(2)
        .into_any_element()
    }

    /// Runs a row picked in the native tab menu only if the menu would still offer it: its rows
    /// were fixed when it opened, and a capture or re-transcription may have started since.
    fn choose_tab_action(&mut self, action: TabAction, cx: &mut Context<Self>) {
        if self
            .tab_menu_items(cx)
            .iter()
            .any(|(current, _, disabled)| *current == action && !disabled)
        {
            self.tab_action(action, cx);
        }
    }

    fn tab_action(&mut self, action: TabAction, cx: &mut Context<Self>) {
        let (runtime, session) = (self.runtime.clone(), self.session.clone());
        match action {
            TabAction::Copy => {
                let text = transcript_text(&self.segments);
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    crate::application::toasts::success("Transcript copied to clipboard", cx);
                }
            }
            TabAction::ResumeListening => cx.emit(TranscriptEvent::ResumeListening),
            TabAction::Retranscribe => self.uploads.update(cx, |uploads, cx| {
                uploads.retranscribe(&runtime, session, cx)
            }),
            TabAction::ClearTranscript => {
                let capture_active = cx
                    .try_global::<MeetingServices>()
                    .is_some_and(|services| services.capture.is_active(&session));
                if self.deleting || capture_active {
                    return;
                }
                match TranscriptStore(runtime).clear(session.clone()) {
                    Ok(reply) => {
                        self.deleting = true;
                        self.picker = None;
                        self.find = None;
                        self.error = None;
                        let uploads = self.uploads.clone();
                        cx.spawn(async move |this, cx| {
                            let result = reply.receive().await;
                            cx.update(|cx| {
                                if result.is_ok() {
                                    uploads.update(cx, |uploads, cx| {
                                        uploads.clear_failed(&session, cx)
                                    });
                                }
                                let _ = this.update(cx, |this, cx| {
                                    this.deleting = false;
                                    match result {
                                        Ok(()) => {
                                            this.editors.clear();
                                            this.pending_splits.retain(|_, state| {
                                                matches!(state, SplitState::Saving { .. })
                                            });
                                            this.clear_selection();
                                            this.text_selection.reset();
                                            this.word_layouts.clear();
                                            this.pending_seek = None;
                                            crate::application::toasts::success(
                                                "Transcript cleared",
                                                cx,
                                            );
                                        }
                                        Err(error) => {
                                            crate::application::toasts::error(
                                                error.to_string(),
                                                cx,
                                            );
                                        }
                                    }
                                    cx.notify();
                                });
                            });
                        })
                        .detach();
                    }
                    Err(error) => crate::application::toasts::error(error.to_string(), cx),
                }
            }
            TabAction::DeleteRecording => self.uploads.update(cx, |uploads, cx| {
                uploads.delete_recording(&runtime, session, cx)
            }),
        }
        cx.notify();
    }

    /// Shipping's scroll-to-top and scroll-to-bottom controls, shown once the transcript scrolls.
    fn scroll_controls(&self, colors: Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let max = self.scroll.handle().max_offset().y;
        if max <= px(0.) {
            return None;
        }
        let offset = -self.scroll.handle().offset().y;
        let at_top = offset <= px(0.);
        let at_bottom =
            (self.live(cx).is_some() && self.scroll.is_pinned()) || self.scroll.is_at_bottom();
        let button = |id: &'static str, path: &'static str, disabled: bool| {
            div()
                .id(id)
                .size_8()
                .flex()
                .items_center()
                .justify_center()
                .when_else(
                    disabled,
                    |button| button.opacity(0.3),
                    move |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(colors.muted.opacity(0.55)))
                    },
                )
                .child(
                    svg()
                        .path(path)
                        .size(px(14.))
                        .text_color(colors.muted_foreground.opacity(0.45))
                        .group_hover("transcript-scroll", move |style| {
                            style.text_color(colors.foreground)
                        }),
                )
        };
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_1()
                .flex()
                .items_center()
                .child(
                    div()
                        .id("transcript-scroll-controls")
                        .group("transcript-scroll")
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .rounded(crate::ui::theme::radius::LG)
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .hover(move |style| {
                            style
                                .border_color(colors.border.opacity(0.5))
                                .bg(colors.background.opacity(0.65))
                                .shadow_sm()
                        })
                        .child({
                            let top = crate::i18n::t_resolved("Scroll to top", cx);
                            crate::i18n::locale_scope(
                                "transcript-scroll-top-locale",
                                top.locale,
                                button("transcript-scroll-top", "editor/ArrowUp02Icon.svg", at_top)
                                    .a11y_button(top.text)
                                    .a11y_disabled(at_top)
                                    .when(!at_top, |button| {
                                        button.on_click(cx.listener(|this, _, _, cx| {
                                            this.user_scrolled_away = true;
                                            this.scroll.scroll_to_top();
                                            cx.notify();
                                        }))
                                    }),
                            )
                        })
                        .child(
                            div()
                                .h(px(1.))
                                .w_full()
                                .bg(colors.border.opacity(0.2))
                                .group_hover("transcript-scroll", move |style| {
                                    style.bg(colors.border.opacity(0.6))
                                }),
                        )
                        .child({
                            let bottom = crate::i18n::t_resolved("Scroll to bottom", cx);
                            crate::i18n::locale_scope(
                                "transcript-scroll-bottom-locale",
                                bottom.locale,
                                button(
                                    "transcript-scroll-bottom",
                                    "editor/ArrowDown02Icon.svg",
                                    at_bottom,
                                )
                                .a11y_button(bottom.text)
                                .a11y_disabled(at_bottom)
                                .when(!at_bottom, |button| {
                                    button.on_click(cx.listener(|this, _, _, cx| {
                                        this.user_scrolled_away = false;
                                        this.scroll.scroll_to_bottom();
                                        cx.notify();
                                    }))
                                }),
                            )
                        }),
                ),
        )
    }
}

impl Focusable for TranscriptView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_rows_render_into_speaker_segments() {
        let rows = [json!({
            "id": "t",
            "started_at_ms": 0,
            "words_json": json!([
                {"id":"a","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
                {"id":"b","text":" there.","start_ms":200,"end_ms":400,"channel":0},
                {"id":"c","text":"Hi","start_ms":3000,"end_ms":3200,"channel":1}
            ]).to_string(),
            "speaker_hints_json": "[]"
        })];
        let rendered = segments(&rows).unwrap();
        assert_eq!(
            rendered.word_transcripts.get("c").map(AsRef::as_ref),
            Some("t")
        );
        assert_eq!(rendered.segments.len(), 2);
        assert_eq!(rendered.segments[0].text.trim(), "Hello there.");
        assert_eq!(
            rendered.segments[1].key.channel,
            ChannelProfile::RemoteParty
        );
    }

    #[test]
    fn segment_colors_match_shipping_oklch_palette() {
        let key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };
        // chroma.oklch(0.55, 0.15, hue).hex() in shipping.
        assert_eq!(segment_color(&key, false), Hsla::from(rgb(0xb7445d)));
        let remote = SegmentKey {
            channel: ChannelProfile::RemoteParty,
            ..key
        };
        assert_eq!(segment_color(&remote, false), Hsla::from(rgb(0x008b85)));
    }

    fn word(id: Option<&str>, text: &str, final_: bool) -> SegmentWord {
        SegmentWord {
            text: text.into(),
            start_ms: 0,
            end_ms: 0,
            channel: ChannelProfile::DirectMic,
            is_final: final_,
            id: id.map(Into::into),
        }
    }

    #[test]
    fn live_words_replace_stored_ones_and_one_speaker_stays_one_segment() {
        let key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };
        let stored = vec![RenderedTranscriptSegment {
            provisional_speaker: None,
            id: "stored".into(),
            key: key.clone(),
            speaker_label: "Speaker 1".into(),
            start_ms: 0,
            end_ms: 900,
            text: "Hello there".into(),
            words: vec![
                word(Some("a"), "Hello", true),
                word(Some("b"), " there", true),
            ],
        }];
        let live = vec![Arc::new(LiveTranscriptSegment {
            id: "live".into(),
            key,
            start_ms: 500,
            end_ms: 1500,
            text: String::new(),
            words: vec![word(Some("b"), " there", true), word(None, " frie", false)],
        })];
        let rows = merge(&stored, &live, &HashMap::new(), None, None, None, 0, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label.as_ref(), "Speaker 1");
        let (text, highlights, _) = row_text(&rows[0], None, None, false, gpui::black());
        assert_eq!(text, "Hello there frie");
        assert_eq!(highlights.len(), 1);
        assert_eq!(&text[highlights[0].0.clone()], "frie");
    }

    #[test]
    fn a_live_remote_turn_shows_the_only_other_participant_beside_an_older_numbered_voice() {
        let key = SegmentKey {
            channel: ChannelProfile::RemoteParty,
            speaker_index: Some(0),
            speaker_human_id: None,
        };
        let stored = vec![RenderedTranscriptSegment {
            provisional_speaker: None,
            id: "stored".into(),
            key: key.clone(),
            speaker_label: "Speaker 1".into(),
            start_ms: 0,
            end_ms: 400,
            text: "Hello".into(),
            words: vec![word(Some("a"), "Hello", true)],
        }];
        let live = vec![Arc::new(LiveTranscriptSegment {
            id: "live".into(),
            key,
            start_ms: 2000,
            end_ms: 2400,
            text: String::new(),
            words: vec![word(Some("b"), "Later", true)],
        })];
        let ana = RenderTranscriptHuman {
            human_id: "h-ana".into(),
            name: "Ana Lima".into(),
        };
        let rows = merge(
            &stored,
            &live,
            &HashMap::new(),
            None,
            None,
            None,
            0,
            Some(&ana),
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_ref())
                .collect::<Vec<_>>(),
            ["Speaker 1", "Ana Lima"]
        );
    }

    #[test]
    fn the_played_sentence_is_highlighted_and_words_keep_their_ranges() {
        let key = SegmentKey {
            channel: ChannelProfile::DirectMic,
            speaker_index: None,
            speaker_human_id: None,
        };
        let timed = |id: &str, text: &str, start_ms: i64, end_ms: i64| SegmentWord {
            start_ms,
            end_ms,
            ..word(Some(id), text, true)
        };
        let row = Row {
            id: "s".into(),
            transcript: None,
            key,
            label: "Speaker 1".into(),
            is_self: false,
            start_ms: 0,
            words: vec![
                timed("a", "One.", 0, 100),
                timed("b", " Two", 200, 300),
                timed("c", " three.", 300, 400),
            ],
            text: String::new(),
        };
        let (text, highlights, ranges) = row_text(&row, Some(250), Some(0), false, gpui::black());
        assert_eq!(text, "One. Two three.");
        assert_eq!(&text[ranges[1].clone()], "Two");
        let playing = highlights
            .iter()
            .find(|(_, style)| style.background_color.is_some_and(|color| color.a < 0.6))
            .map(|(range, _)| &text[range.clone()]);
        // Shipping's line span holds the space before it too.
        assert_eq!(playing, Some(" Two three."));
        assert_eq!(
            highlights.len(),
            2,
            "the played sentence and the hovered word"
        );
        // A hover left on a word that a sync removed once indexed past the words and panicked.
        let (_, highlights, _) = row_text(&row, None, Some(5), false, gpui::black());
        assert!(highlights.is_empty());
        assert_eq!(normalize("  Hi \n there "), "Hi there");
    }

    #[test]
    fn screens_follow_shipping_capture_states() {
        let mut live = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        assert_eq!(
            screen(None, Some(&live), false, false),
            Screen::Listening { finalizing: false }
        );
        live.capture = CaptureMode::RecordOnly;
        assert_eq!(
            screen(None, Some(&live), true, false),
            Screen::Batch {
                requested_live: false
            }
        );
        live.capture = CaptureMode::SetupRequired(crate::meeting::config::Setup::Provider);
        assert_eq!(
            screen(None, Some(&live), false, false),
            Screen::SetupRequired(crate::meeting::config::Setup::Provider)
        );
        assert_eq!(
            screen(None, Some(&live), true, false),
            Screen::Ready,
            "a note's existing words stay in view"
        );
        live.mode = SessionMode::Finalizing;
        assert_eq!(
            screen(None, Some(&live), false, false),
            Screen::SetupRequired(crate::meeting::config::Setup::Provider),
            "finalizing saves the audio rather than a transcript"
        );
        live.mode = SessionMode::Active;
        live.capture = CaptureMode::FallbackRecordOnly;
        live.paused = Some("paused".into());
        assert_eq!(
            screen(None, Some(&live), false, false),
            Screen::Batch {
                requested_live: true
            }
        );
        assert_eq!(screen(None, Some(&live), true, false), Screen::Ready);
        live.mode = SessionMode::Finalizing;
        live.paused = None;
        assert_eq!(
            screen(None, Some(&live), false, false),
            Screen::Listening { finalizing: true }
        );
        assert_eq!(
            screen(None, None, false, true),
            Screen::Empty {
                audio: true,
                error: None
            }
        );
        assert_eq!(screen(None, None, true, false), Screen::Ready);
        // A running upload or re-transcription replaces every other screen; a failure shows
        // only while there are no words.
        let running = Job::Running {
            phase: Phase::Transcribing,
            percentage: 0.4,
        };
        assert_eq!(
            screen(Some(&running), None, true, true),
            Screen::RunningBatch {
                phase: Phase::Transcribing,
                percentage: 0.4
            }
        );
        let failed = Job::Failed("No speech was detected in the audio.".into());
        assert_eq!(
            screen(Some(&failed), None, false, true),
            Screen::Empty {
                audio: true,
                error: Some("No speech was detected in the audio.".into())
            }
        );
        assert_eq!(screen(Some(&failed), None, true, true), Screen::Ready);
    }

    #[test]
    fn only_adjacent_segments_of_one_channel_merge_into_a_first_segment_with_a_known_speaker() {
        let row = |id: &str, channel, speaker_index| Row {
            id: id.into(),
            transcript: Some(Arc::from("t")),
            key: SegmentKey {
                channel,
                speaker_index,
                speaker_human_id: None,
            },
            label: SharedString::default(),
            is_self: false,
            start_ms: 0,
            words: vec![word(Some(id), "hi", true)],
            text: "hi".into(),
        };
        let rows = [
            row("a", ChannelProfile::DirectMic, Some(0)),
            row("b", ChannelProfile::DirectMic, Some(1)),
            row("c", ChannelProfile::DirectMic, Some(0)),
            row("d", ChannelProfile::RemoteParty, Some(0)),
            row("e", ChannelProfile::RemoteParty, None),
            row("f", ChannelProfile::RemoteParty, Some(2)),
        ];
        let transcripts: HashMap<String, Arc<str>> = ["a", "b", "c", "d", "e", "f"]
            .map(|id| (id.to_owned(), Arc::from("t")))
            .into();
        let target = |ids: &[&str]| {
            let selected = ids.iter().map(|id| id.to_string()).collect();
            merge_target(&rows, &selected, &transcripts).map(|(row, _)| row.id.clone())
        };
        assert_eq!(target(&["a", "b", "c"]).as_deref(), Some("a"));
        assert_eq!(target(&["a"]), None, "one segment");
        assert_eq!(target(&["a", "c"]), None, "not adjacent");
        assert_eq!(target(&["c", "d"]), None, "another channel");
        assert_eq!(target(&["e", "f"]), None, "the first speaker is unknown");
    }

    #[test]
    fn segment_selection_toggles_ranges_and_extends_from_the_anchor() {
        let order: Vec<String> = ["a", "b", "c", "d"].map(String::from).into();
        let mut selected = HashSet::new();
        select(&mut selected, None, &order, "b", false);
        select(&mut selected, Some("b"), &order, "d", true);
        assert_eq!(selected, ["b", "c", "d"].map(String::from).into());
        select(&mut selected, Some("d"), &order, "c", false);
        assert!(!selected.contains("c"));
        assert_eq!(
            extend(&order, "b", true),
            Some(["a", "b"].map(String::from).into())
        );
        assert_eq!(
            extend(&order, "b", false),
            Some(["b", "c", "d"].map(String::from).into())
        );
    }

    fn sql(runtime: &RuntimeHandle, sql: &'static str) -> Vec<Value> {
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), vec![])
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap()
    }

    fn settle(
        cx: &mut gpui::VisualTestContext,
        done: &dyn Fn(&mut gpui::VisualTestContext) -> bool,
    ) {
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("transcript did not settle");
    }

    /// A transcript of "Hello there." in edit mode, and its segment's editor id.
    fn editing(
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        RuntimeHandle,
        Entity<TranscriptView>,
        &mut gpui::VisualTestContext,
        String,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[{"id":"a","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"b","text":" there.","start_ms":200,"end_ms":400,"channel":0}]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| !view.segments.is_empty())
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| !view.editors.is_empty())
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        (directory, runtime, view, cx, id)
    }

    fn stored_words(runtime: &RuntimeHandle) -> String {
        sql(runtime, "SELECT words_json FROM transcripts WHERE id = 't'")[0]["words_json"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// A transcript edit was once marked saved before its save finished: after a failed
    /// save, blurring retried nothing and leaving edit mode dropped the draft.
    #[gpui::test]
    fn a_failed_transcript_edit_is_kept_and_saved_on_the_next_blur(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, view, cx, id) = editing(cx);
        // A locked note refuses the save.
        sql(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's'");
        view.update(cx, |view, cx| {
            let input = view.editors[&id].input.clone();
            input.update(cx, |input, cx| input.set_text("Hello world.".into(), cx));
            view.commit(&id, cx);
        });
        settle(cx, &|cx| view.read_with(cx, |view, _| view.error.is_some()));
        view.update(cx, |view, cx| view.set_edit_mode(false, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| !view.editors[&id].is_saving())
        });
        sql(&runtime, "UPDATE sessions SET locked = 0 WHERE id = 's'");
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        // Blur commits; repeated, it waits out any save still in flight from before.
        settle(cx, &|cx| {
            view.update(cx, |view, cx| view.commit(&id, cx));
            stored_words(&runtime).contains("world.")
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Reverting a segment to its saved text while another edit was still saving skipped the
    /// revert as unchanged, so the in-flight edit was stored.
    #[gpui::test]
    fn reverting_a_segment_during_a_save_stores_the_reverted_text(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, view, cx, id) = editing(cx);
        // Holds the database queue so the edit's save stays in flight.
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());
        view.update(cx, |view, cx| {
            input.update(cx, |input, cx| input.set_text("Hello world.".into(), cx));
            view.commit(&id, cx);
            input.update(cx, |input, cx| input.set_text("Hello there.".into(), cx));
            view.set_edit_mode(false, cx);
        });
        release.send(()).unwrap();
        futures::executor::block_on(blocker.receive()).unwrap();
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.editors
                    .get(&id)
                    .is_none_or(|editor| !editor.is_saving())
            })
        });
        let words = stored_words(&runtime);
        assert!(
            words.contains("there.") && !words.contains("world."),
            "{words}"
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn live_segment(id: &str, start_ms: i64, text: &str) -> Arc<LiveTranscriptSegment> {
        Arc::new(LiveTranscriptSegment {
            id: id.into(),
            key: SegmentKey {
                channel: ChannelProfile::DirectMic,
                speaker_index: Some(0),
                speaker_human_id: None,
            },
            start_ms,
            end_ms: start_ms + 500,
            text: text.into(),
            words: vec![SegmentWord {
                id: None,
                text: format!(" {text}"),
                start_ms,
                end_ms: start_ms + 500,
                channel: ChannelProfile::DirectMic,
                is_final: false,
            }],
        })
    }

    #[gpui::test]
    fn live_transcript_bottom_anchor_releases_on_small_upward_scroll_and_repins_at_bottom(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        let stored_words: Vec<_> = (0..18)
            .map(|index| {
                json!({
                    "id": format!("w{index}"),
                    "text": format!("Line {index} with plenty of spoken content."),
                    "start_ms": index * 3_000,
                    "end_ms": index * 3_000 + 400,
                    "channel": index % 2,
                })
            })
            .collect();
        let insert = runtime
            .submit({
                let words = serde_json::to_string(&stored_words).unwrap();
                move |services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
                             VALUES ('t', 's', 0, 60000, ?)"
                                .into(),
                            vec![json!(words)],
                        )
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })
                }
            })
            .unwrap();
        futures::executor::block_on(insert.receive()).unwrap();

        let live = cx.update(LiveState::install);
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        cx.simulate_resize(gpui::size(px(360.), px(220.)));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| !view.segments.is_empty())
        });

        // Inactive transcript opens at the top, not pinned to the bottom.
        view.read_with(cx, |view, _| {
            assert_eq!(view.scroll.handle().offset().y, px(0.));
            assert!(!view.scroll.is_pinned());
            assert!(view.scroll.handle().max_offset().y > px(150.));
        });

        // Activating live capture pins to the bottom as live segments arrive.
        let mut meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        meeting.segments = Arc::from([live_segment("live-1", 70_000, "First live sentence.")]);
        live.update(cx, |state, cx| state.set(Some(meeting.clone()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.scroll.is_pinned() && view.scroll.is_at_bottom()
            })
        });

        let center = view.read_with(cx, |view, _| view.scroll.handle().bounds().center());

        // Even a 20px upward scroll (well below the old 120px gravity well) detaches immediately.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(20.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let offset_while_reading = view.read_with(cx, |view, _| {
            assert!(!view.scroll.is_pinned());
            assert!(view.user_scrolled_away);
            view.scroll.handle().offset().y
        });

        // Subsequent live segments must not drag the reader back to the bottom.
        meeting.segments = Arc::from([
            live_segment("live-1", 70_000, "First live sentence."),
            live_segment("live-2", 75_000, "Second live sentence arrives."),
            live_segment("live-3", 80_000, "Third live sentence arrives."),
        ]);
        live.update(cx, |state, cx| state.set(Some(meeting.clone()), cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let remaining = view.read_with(cx, |view, _| {
            assert!(!view.scroll.is_pinned());
            assert_eq!(view.scroll.handle().offset().y, offset_while_reading);
            view.scroll.distance_from_bottom()
        });

        // Scrolling back to the bottom re-pins and follows subsequent chunks.
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), -remaining - px(40.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        view.read_with(cx, |view, _| {
            assert!(view.scroll.is_pinned());
            assert!(!view.user_scrolled_away);
            assert!(view.scroll.is_at_bottom());
        });

        meeting.segments = Arc::from([
            live_segment("live-1", 70_000, "First live sentence."),
            live_segment("live-2", 75_000, "Second live sentence arrives."),
            live_segment("live-3", 80_000, "Third live sentence arrives."),
            live_segment("live-4", 85_000, "Fourth live sentence follows."),
        ]);
        live.update(cx, |state, cx| state.set(Some(meeting), cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(view.scroll.is_pinned());
            assert!(view.scroll.is_at_bottom());
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// A recording transcribed on this device instead of as chosen says why under its Batch, live
    /// or paused status and under its live words; one transcribed as chosen shows no such line.
    #[gpui::test]
    fn a_recording_transcribed_on_this_device_says_why_in_its_transcript(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        let live = cx.update(LiveState::install);
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| view.read_with(cx, |view, _| view.loaded));
        let says_why = |meeting: &LiveMeeting, cx: &mut gpui::VisualTestContext| {
            live.update(cx, |state, cx| state.set(Some(meeting.clone()), cx));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("transcript-on-device").is_some()
        };

        let mut meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        assert!(!says_why(&meeting, cx));
        meeting.substituted = Some(crate::meeting::config::Setup::ApiKey);
        assert!(says_why(&meeting, cx), "under the live status");
        meeting.paused = Some("Live transcription paused.".into());
        assert!(says_why(&meeting, cx), "under the paused status");
        meeting.paused = None;
        meeting.capture = CaptureMode::RecordOnly;
        assert!(says_why(&meeting, cx), "under the Batch status");
        meeting.capture = CaptureMode::Live;
        meeting.segments = Arc::from([live_segment("live-1", 0, "First live sentence.")]);
        assert!(says_why(&meeting, cx), "under the live words");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn tab_menu_offers_clear_transcript_when_idle(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, view, cx, _) = editing(cx);
        let clear_item = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                view.tab_menu_items(cx)
                    .into_iter()
                    .find(|(action, _, _)| *action == TabAction::ClearTranscript)
                    .map(|(action, _, disabled)| (action, disabled))
            })
        };
        assert_eq!(clear_item(cx), Some((TabAction::ClearTranscript, false)));
        view.update(cx, |view, cx| {
            view.tab_action(TabAction::ClearTranscript, cx)
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.is_empty() && !view.deleting)
        });
        assert_eq!(clear_item(cx), Some((TabAction::ClearTranscript, true)));
        // A native menu keeps the rows it opened with: a Clear picked from it after the menu
        // stopped offering Clear does nothing.
        view.update(cx, |view, cx| {
            view.choose_tab_action(TabAction::ClearTranscript, cx)
        });
        assert!(!view.read_with(cx, |view, _| view.deleting));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn rejected_clear_transcript_preserves_unsaved_segment_draft(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, view, cx, id) = editing(cx);
        sql(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's'");
        view.update(cx, |view, cx| {
            let input = view.editors[&id].input.clone();
            input.update(cx, |input, cx| input.set_text("Unsaved draft.".into(), cx));
            view.tab_action(TabAction::ClearTranscript, cx);
        });
        assert!(view.read_with(cx, |view, _| view.deleting));
        settle(cx, &|cx| view.read_with(cx, |view, _| !view.deleting));
        view.read_with(cx, |view, cx| {
            let editor = view
                .editors
                .get(&id)
                .expect("rejected clear should preserve the segment editor");
            assert!(editor.unsaved(cx));
            assert_eq!(editor.input.read(cx).buffer.text, "Unsaved draft.");
            assert!(!view.segments.is_empty());
        });
        assert!(stored_words(&runtime).contains("Hello"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn clearing_transcript_dismisses_failed_upload_only_on_success(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime, view, cx, _) = editing(cx);
        let session = SessionId("s".into());
        view.update(cx, |view, cx| {
            view.uploads.update(cx, |uploads, cx| {
                uploads.drop_audio(&runtime, session.clone(), PathBuf::from("call.wav"), cx);
            });
        });
        view.read_with(cx, |view, cx| {
            assert!(matches!(
                view.uploads.read(cx).job(&session),
                Some(Job::Failed(_))
            ));
        });

        sql(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's'");
        view.update(cx, |view, cx| {
            view.tab_action(TabAction::ClearTranscript, cx);
        });
        settle(cx, &|cx| view.read_with(cx, |view, _| !view.deleting));
        view.read_with(cx, |view, cx| {
            assert!(
                matches!(view.uploads.read(cx).job(&session), Some(Job::Failed(_))),
                "failed clear should preserve the prior upload failure"
            );
        });

        sql(&runtime, "UPDATE sessions SET locked = 0 WHERE id = 's'");
        view.update(cx, |view, cx| {
            view.tab_action(TabAction::ClearTranscript, cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.is_empty() && !view.deleting)
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.uploads.read(cx).job(&session), None);
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn transcript_drag_selects_and_copies_without_seeking_while_clicks_seek_and_modifiers_select_segments(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 4000, '[
              {"id":"a","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"b","text":" there.","start_ms":200,"end_ms":400,"channel":0},
              {"id":"c","text":"General","start_ms":3000,"end_ms":3300,"channel":1},
              {"id":"d","text":" Kenobi.","start_ms":3300,"end_ms":3600,"channel":1}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        cx.simulate_resize(gpui::size(px(640.), px(480.)));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 2)
        });
        view.update(cx, |view, cx| {
            view.set_audio(Some(PathBuf::from("call.wav")), cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let painted = view.read_with(cx, |view, _| {
            view.text_selection.current_painted().borrow().clone()
        });
        assert_eq!(painted.len(), 2);
        let seg0 = &painted[0];
        let seg1 = &painted[1];
        assert_eq!(seg0.text.as_ref(), "Hello there.");
        assert_eq!(seg1.text.as_ref(), "General Kenobi.");

        let there_start = seg0.text.find("there.").unwrap();
        let there_end = seg0.text.len();
        let there_rect =
            selectable_text::layout_byte_rects(&seg0.layout, there_start..there_end, false)[0];
        let general_end = "General".len();
        let general_rect =
            selectable_text::layout_byte_rects(&seg1.layout, 0..general_end, false)[0];

        // Plain single-click on a word without drag seeks playback once the double-click window
        // elapses and leaves no text selected.
        let click_pt = there_rect.center();
        cx.simulate_mouse_down(click_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(click_pt, MouseButton::Left, gpui::Modifiers::none());
        view.read_with(cx, |view, _| assert!(view.sought_ms.is_empty()));
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.sought_ms, [200]);
            assert!(view.selected.is_empty());
        });
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".into())
        );

        // Full native double-click (`count 1` down+up then `count 2` down+up) on a seekable word
        // selects the word without triggering playback seek.
        cx.simulate_event(MouseDownEvent {
            position: click_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: click_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 1,
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        cx.simulate_event(MouseDownEvent {
            position: click_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: click_pt,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
        });
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("there".into())
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.sought_ms, [200], "double-click must not seek audio");
        });

        // Dragging across speaker segments copies joined text without triggering audio seek.
        let drag_start = gpui::point(there_rect.left() + px(1.), there_rect.center().y);
        let drag_end = gpui::point(general_rect.right() - px(1.), general_rect.center().y);
        cx.simulate_mouse_down(drag_start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(drag_end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(drag_end, MouseButton::Left, gpui::Modifiers::none());
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("there.\n\nGeneral".into())
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.sought_ms, [200], "drag must not seek audio");
        });

        // Modifier clicks select whole segments for the action bar without seeking audio or
        // retaining text selection.
        let mut secondary = gpui::Modifiers::none();
        if cfg!(target_os = "macos") {
            secondary.platform = true;
        } else {
            secondary.control = true;
        }
        cx.simulate_mouse_down(there_rect.center(), MouseButton::Left, secondary);
        cx.simulate_mouse_up(there_rect.center(), MouseButton::Left, secondary);
        cx.simulate_mouse_down(
            general_rect.center(),
            MouseButton::Left,
            gpui::Modifiers::shift(),
        );
        cx.simulate_mouse_up(
            general_rect.center(),
            MouseButton::Left,
            gpui::Modifiers::shift(),
        );
        cx.executor()
            .advance_clock(selectable_text::platform_double_click_interval());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected.len(), 2);
            assert_eq!(view.sought_ms, [200], "modifier clicks must not seek audio");
        });
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".into())
        );

        // Escape clears segment selection; Cmd/Ctrl+A selects and copies all transcript text,
        // and Escape clears text selection so Copy leaves the clipboard unchanged.
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.selected.is_empty()));

        cx.simulate_keystrokes("secondary-a");
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Hello there.\n\nGeneral Kenobi.".into())
        );
        cx.simulate_keystrokes("escape");
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".into())
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Right-clicking the transcript's text opened no menu, so its text could only be copied or
    /// selected with the keyboard.
    #[gpui::test]
    fn right_click_on_the_transcript_text_offers_copy_for_a_selection_and_select_all(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 4000, '[
              {"id":"a","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"b","text":" there.","start_ms":200,"end_ms":400,"channel":0},
              {"id":"c","text":"General","start_ms":3000,"end_ms":3300,"channel":1},
              {"id":"d","text":" Kenobi.","start_ms":3300,"end_ms":3600,"channel":1}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        cx.simulate_resize(gpui::size(px(640.), px(480.)));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 2)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let painted = view.read_with(cx, |view, _| {
            view.text_selection.current_painted().borrow().clone()
        });
        let hello =
            selectable_text::layout_byte_rects(&painted[0].layout, 0.."Hello".len(), false)[0];
        let word = hello.center();
        let right_click = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_mouse_down(word, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(word, MouseButton::Right, gpui::Modifiers::none());
            cx.run_until_parked();
        };

        right_click(cx);
        assert!(cx.debug_bounds("transcript-text-copy").is_none());
        let select_all = cx.debug_bounds("transcript-text-select-all").unwrap();
        cx.simulate_click(select_all.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("transcript-text-select-all").is_none());
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Hello there.\n\nGeneral Kenobi.".into())
        );

        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        right_click(cx);
        let copy = cx.debug_bounds("transcript-text-copy").unwrap();
        cx.simulate_click(copy.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Hello there.\n\nGeneral Kenobi.".into())
        );
        assert!(cx.debug_bounds("transcript-text-copy").is_none());

        right_click(cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("transcript-text-select-all").is_none());

        // A click on the text outside the menu (which opens rightward from the pointer) only
        // dismisses it, so the selection is still there to copy.
        right_click(cx);
        cx.simulate_click(
            gpui::point(hello.left() + px(1.), word.y),
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds("transcript-text-select-all").is_none());
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Hello there.\n\nGeneral Kenobi.".into())
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: pressing Enter at the cursor in transcript write mode must open the
    /// speaker picker and split a single-speaker segment (while ignoring Shift+Enter and active
    /// IME composition, preserving unsaved edits on Escape, and keeping word timestamps intact).
    #[gpui::test]
    fn write_mode_enter_at_cursor_splits_single_speaker_segment_and_preserves_edits(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Imported')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 2000, '[
              {"id":"w1","text":"First","start_ms":100,"end_ms":300,"channel":0},
              {"id":"w2","text":" line.","start_ms":300,"end_ms":900,"channel":0},
              {"id":"w3","text":" Second","start_ms":1200,"end_ms":1400,"channel":0},
              {"id":"w4","text":" line.","start_ms":1400,"end_ms":1800,"channel":0}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 1)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());

        // Focus editor and place cursor before "Second".
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.buffer.move_to(12, false);
                cx.notify();
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // Active IME composition must not open the speaker picker on Enter.
        input.update(cx, |input, cx| {
            input.buffer.marked = Some(12..12);
            cx.notify();
        });
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.picker.is_none()));
        input.update(cx, |input, cx| {
            input.buffer.marked = None;
            cx.notify();
        });

        // Shift+Enter inserts a newline instead of opening the speaker picker.
        cx.simulate_keystrokes("shift-enter");
        assert!(view.read_with(cx, |view, _| view.picker.is_none()));
        assert!(input.read_with(cx, |input, _| input.buffer.text.contains('\n')));

        // Edit text, position cursor at "Second", press Enter -> picker opens, Escape cancels
        // without persisting or losing the edited text.
        input.update(cx, |input, cx| {
            input.set_text("Edited line. Second line.".into(), cx);
            input.buffer.move_to(13, false);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |view, _| {
            let split = view
                .picker
                .as_ref()
                .and_then(|picker| picker.split_target())
                .expect("Enter at cursor should open split picker");
            assert_eq!(split.text, "Edited line. Second line.");
            assert_eq!(&split.text[split.range.clone()], "Second line.");
            assert!(!view.picker.as_ref().unwrap().apply_all);
        });
        assert!(
            stored_words(&runtime).contains("First"),
            "opening split preview must not mutate DB before confirmation"
        );

        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |view, _| assert!(view.picker.is_none()));
        assert_eq!(
            input.read_with(cx, |input, _| input.buffer.text.clone()),
            "Edited line. Second line."
        );
        assert!(cx.update(|window, cx| input.focus_handle(cx).is_focused(window)));

        // Re-open with Enter and confirm Bob -> splits into 2 speaker blocks with timestamps intact.
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.segments.len() == 2
            })
        });
        view.read_with(cx, |view, _| {
            let summary: Vec<(&str, &str, i64, i64)> = view
                .segments
                .iter()
                .map(|seg| {
                    (
                        seg.speaker_label.as_str(),
                        seg.text.as_str(),
                        seg.start_ms,
                        seg.end_ms,
                    )
                })
                .collect();
            assert_eq!(
                summary,
                [
                    ("You", "Edited line.", 100, 900),
                    ("Bob", "Second line.", 1200, 1800),
                ]
            );
            assert!(!view.editors.contains_key(&id));
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        let timings: Vec<(&str, i64, i64)> = persisted
            .iter()
            .map(|word| (word.text.as_str(), word.start_ms, word.end_ms))
            .collect();
        assert_eq!(
            timings,
            [
                ("Edited", 100, 300),
                ("line.", 300, 900),
                ("Second", 1200, 1400),
                ("line.", 1400, 1800),
            ]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: pressing Enter on a non-empty text selection in write mode isolates the
    /// selected text into its own speaker block (3 blocks for middle selection, 2 for start/end),
    /// while edge cursors avoid empty segments or stray newlines.
    #[gpui::test]
    fn write_mode_enter_on_selection_splits_into_speaker_blocks_and_handles_edge_cursors(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Split Selection')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w1","text":"Alpha","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w2","text":" beta","start_ms":100,"end_ms":200,"channel":0},
              {"id":"w3","text":" gamma","start_ms":200,"end_ms":300,"channel":0},
              {"id":"w4","text":" delta","start_ms":300,"end_ms":400,"channel":0},
              {"id":"w5","text":" epsilon","start_ms":400,"end_ms":500,"channel":0}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 1)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });

        let focus_editor_for = |cx: &mut gpui::VisualTestContext, needle: &str| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let input = view.read_with(cx, |view, cx| {
                view.editors
                    .values()
                    .find(|editor| editor.input.read(cx).buffer.text == needle)
                    .map(|editor| editor.input.clone())
                    .unwrap_or_else(|| panic!("editor for {needle:?} not found"))
            });
            cx.update(|window, cx| {
                input.update(cx, |input, cx| {
                    input.focus_handle(cx).focus(window, cx);
                    cx.notify();
                });
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            input
        };

        // 1. Edge cursor at end of segment: Enter is a no-op with no newline or empty segment.
        let input = focus_editor_for(cx, "Alpha beta gamma delta epsilon");
        input.update(cx, |input, _| {
            let end = input.buffer.text.len();
            input.buffer.move_to(end, false);
        });
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.picker.is_none()));
        assert_eq!(
            input.read_with(cx, |input, _| input.buffer.text.clone()),
            "Alpha beta gamma delta epsilon"
        );

        // 2. Middle selection ("beta gamma delta") -> 3 blocks, creating a new speaker "Carol".
        let start = "Alpha ".len();
        let end = "Alpha beta gamma delta".len();
        input.update(cx, |input, _| {
            input.buffer.move_to(start, false);
            input.buffer.move_to(end, true);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::New("Carol".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.segments.len() == 3
            })
        });
        let summary = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.segments
                    .iter()
                    .map(|seg| (seg.speaker_label.clone(), seg.text.clone()))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            summary(cx),
            [
                ("You".into(), "Alpha".into()),
                ("Carol".into(), "beta gamma delta".into()),
                ("You".into(), "epsilon".into()),
            ]
        );

        // 3. Leading selection ("beta" at start of Carol's block) -> splits into 2 blocks.
        let carol_input = focus_editor_for(cx, "beta gamma delta");
        carol_input.update(cx, |input, _| {
            input.buffer.move_to(0, false);
            input.buffer.move_to("beta".len(), true);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.segments.len() == 4
            })
        });
        assert_eq!(
            summary(cx),
            [
                ("You".into(), "Alpha".into()),
                ("Bob".into(), "beta".into()),
                ("Carol".into(), "gamma delta".into()),
                ("You".into(), "epsilon".into()),
            ]
        );

        // 4. Trailing selection ("delta" at end of Carol's block) -> splits into 2 blocks.
        let carol_tail_input = focus_editor_for(cx, "gamma delta");
        carol_tail_input.update(cx, |input, _| {
            let start = "gamma ".len();
            let end = input.buffer.text.len();
            input.buffer.move_to(start, false);
            input.buffer.move_to(end, true);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("alice".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.segments.len() == 5
            })
        });
        assert_eq!(
            summary(cx),
            [
                ("You".into(), "Alpha".into()),
                ("Bob".into(), "beta".into()),
                ("Carol".into(), "gamma".into()),
                ("Alice".into(), "delta".into()),
                ("You".into(), "epsilon".into()),
            ]
        );

        // 5. Edge cursor at start (offset 0) of "Alpha": reassigns the whole segment without
        // creating any empty leading segment.
        let alpha_input = focus_editor_for(cx, "Alpha");
        alpha_input.update(cx, |input, _| input.buffer.move_to(0, false));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("alice".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none()
                    && view
                        .segments
                        .first()
                        .is_some_and(|seg| seg.speaker_label == "Alice")
            })
        });
        assert_eq!(
            summary(cx),
            [
                ("Alice".into(), "Alpha".into()),
                ("Bob".into(), "beta".into()),
                ("Carol".into(), "gamma".into()),
                ("Alice".into(), "delta".into()),
                ("You".into(), "epsilon".into()),
            ]
        );
        assert!(view.read_with(cx, |view, _| {
            view.segments
                .iter()
                .all(|seg| !seg.text.trim().is_empty() && seg.start_ms <= seg.end_ms)
        }));

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: after splitting inside the last word (where the leading segment keeps its
    /// original `stable_segment_id`), the leading editor must refresh to the post-split text so
    /// subsequent edits never re-save the split-off tail under the original speaker.
    #[gpui::test]
    fn mid_word_split_refreshes_surviving_leading_editor_buffer(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Mid-word Split')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 1)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());

        // Split at `Hello wor|ld` and assign `ld` to Bob.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.buffer.move_to("Hello wor".len(), false);
                cx.notify();
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.pending_splits.is_empty() && view.segments.len() == 2
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // The leading segment retains the same ID (`w0..w1`), and its editor must show `"Hello wor"`.
        let leading_input = view.read_with(cx, |view, cx| {
            assert_eq!(view.segments[0].id, id);
            let editor = view
                .editors
                .get(&id)
                .expect("leading segment editor should be recreated after refresh");
            assert_eq!(editor.input.read(cx).buffer.text, "Hello wor");
            editor.input.clone()
        });

        // Editing the refreshed leading editor must save `"Hi wor"` without restoring `"world"`.
        view.update(cx, |view, cx| {
            leading_input.update(cx, |input, cx| input.set_text("Hi wor".into(), cx));
            view.commit(&id, cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.segments.len() == 2
                    && view.segments[0].text == "Hi wor"
                    && view.segments[1].text == "ld"
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        let texts: Vec<&str> = persisted.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["Hi", "wor", "ld"]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: once a split is confirmed, closing the picker or leaving Write mode must
    /// not queue a stale unsplit draft save; clicking outside before confirmation still saves
    /// normally, and a failed confirmed split retains the draft for retry.
    #[gpui::test]
    fn confirmed_split_owns_draft_across_dismiss_and_write_mode_exit_while_failure_keeps_draft_retryable(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Split Ownership')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 1)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());

        // 1. Outside click BEFORE confirmation saves the edited draft normally without splitting.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Hi world".into(), cx);
                input.buffer.move_to("Hi wor".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(view.read_with(cx, |view, _| view.picker.is_some()));
        view.update_in(cx, |view, window, cx| {
            view.dismiss_picker(false, window, cx);
        });
        settle(cx, &|cx| {
            stored_words(&runtime).contains("Hi")
                && view.read_with(cx, |view, _| !view.editors[&id].is_saving())
        });
        assert_eq!(view.read_with(cx, |view, _| view.segments.len()), 1);

        // 2. Outside click AND leaving Write mode AFTER confirmation while the split is in flight
        // must NOT queue a stale unsplit save that overwrites the split.
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Hey world".into(), cx);
                input.buffer.move_to("Hey wor".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update_in(cx, |view, window, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
            // Dismiss picker (outside click) and leave Write mode while split is still queued.
            view.dismiss_picker(false, window, cx);
            view.set_edit_mode(false, cx);
        });
        release.send(()).unwrap();
        futures::executor::block_on(blocker.receive()).unwrap();
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.pending_splits.is_empty() && view.segments.len() == 2
            })
        });
        // Drain runtime queue completely to confirm no stale follow-up save ran after the split.
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hey", "wor", "ld"]
        );

        // 3. A failed confirmed split whose picker was dismissed keeps the draft retryable.
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.contains_key(&id))
        });
        let refreshed_input = view.read_with(cx, |view, _| view.editors[&id].input.clone());
        sql(&runtime, "UPDATE sessions SET locked = 1 WHERE id = 's'");
        cx.update(|window, cx| {
            refreshed_input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Retry wor".into(), cx);
                input.buffer.move_to("Retry w".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update_in(cx, |view, window, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("alice".into()));
            view.confirm_speaker(cx);
            view.dismiss_picker(false, window, cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.pending_splits.is_empty() && view.error.is_some()
            })
        });
        view.read_with(cx, |view, cx| {
            let editor = view
                .editors
                .get(&id)
                .expect("failed split must retain the unsaved editor draft");
            assert!(editor.unsaved(cx));
            assert_eq!(editor.input.read(cx).buffer.text, "Retry wor");
        });
        sql(&runtime, "UPDATE sessions SET locked = 0 WHERE id = 's'");
        view.update(cx, |view, cx| view.commit(&id, cx));
        settle(cx, &|_| stored_words(&runtime).contains("Retry"));

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: closing a standalone `NoteWindow` while an unconfirmed split preview holds
    /// pending transcript edits must cancel the preview, save the text draft without changing
    /// speakers, and await completion; when a split is already confirmed in flight, flush must
    /// await the split without overwriting it with the unsplit draft.
    #[gpui::test]
    fn note_window_flush_saves_unconfirmed_split_draft_and_awaits_confirmed_split(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Window Close')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" there.","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );
        let open_session = futures::executor::block_on(
            runtime
                .open_session(
                    SessionId("s".into()),
                    desktop_runtime::CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let window_runtime = runtime.clone();
        let vault = directory.path().to_path_buf();
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            crate::note_window::NoteWindow::new(
                window_runtime,
                open_session,
                vault,
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        settle(cx, &|cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        note_window.update(cx, |win, cx| {
            win.note()
                .update(cx, |note, cx| note.select_transcript_tab(cx));
        });
        settle(cx, &|cx| {
            note_window.read_with(cx, |win, cx| {
                win.note()
                    .read(cx)
                    .transcript()
                    .is_some_and(|t| !t.read(cx).segments.is_empty())
            })
        });
        let transcript =
            note_window.read_with(cx, |win, cx| win.note().read(cx).transcript().unwrap());
        transcript.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            transcript.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = transcript.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = transcript.read_with(cx, |view, _| view.editors[&id].input.clone());

        // 1. Edit text, press Enter to open unconfirmed split preview, then flush NoteWindow as
        // Cmd+W close does: draft must save without changing speakers.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Fixed there.".into(), cx);
                input.buffer.move_to("Fixed ".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(transcript.read_with(cx, |view, _| view.picker.is_some()));
        assert!(
            stored_words(&runtime).contains("Hello"),
            "blur on opening split preview must not have saved yet"
        );

        let flush = note_window.update(cx, |win, cx| win.flush(true, cx));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done.clone();
        cx.spawn(|_| async move {
            flush.await.unwrap();
            done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
        settle(cx, &|_| done.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            stored_words(&runtime).contains("Fixed") && !stored_words(&runtime).contains("Hello")
        );
        assert_eq!(
            transcript.read_with(cx, |view, _| view.segments.len()),
            1,
            "unconfirmed split must not assign a new speaker on close"
        );

        // 2. Resume, edit text, confirm a mid-word split while blocked, and flush NoteWindow:
        // flush must await the confirmed split without queueing a stale unsplit save.
        note_window.update(cx, |win, cx| win.resume(cx));
        let (release, held) = futures::channel::oneshot::channel::<()>();
        let blocker = runtime
            .submit(move |_| async move {
                let _ = held.await;
                Ok(())
            })
            .unwrap();
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Updated there.".into(), cx);
                input.buffer.move_to("Updated the".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        transcript.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        let split_flush = note_window.update(cx, |win, cx| win.flush(true, cx));
        let split_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let split_done_flag = split_done.clone();
        cx.spawn(|_| async move {
            split_flush.await.unwrap();
            split_done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
        cx.run_until_parked();
        assert!(
            !split_done.load(std::sync::atomic::Ordering::SeqCst),
            "flush must wait for the in-flight confirmed split"
        );
        release.send(()).unwrap();
        futures::executor::block_on(blocker.receive()).unwrap();
        settle(cx, &|_| {
            split_done.load(std::sync::atomic::Ordering::SeqCst)
        });
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Updated", "the", "re."]
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: closing/flushing an edited unconfirmed split preview on multi-token cues
    /// must preserve original cue boundaries rather than redistributing tokens one per record.
    #[gpui::test]
    fn note_window_flush_preserves_multi_token_cue_boundaries_for_edited_split_preview(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Imported Captions')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 2500, '[
              {"id":"c0","text":"Hello there","start_ms":0,"end_ms":1000,"channel":2},
              {"id":"c1","text":"Good morning","start_ms":1500,"end_ms":2500,"channel":2}
            ]')"#,
        );
        let open_session = futures::executor::block_on(
            runtime
                .open_session(
                    SessionId("s".into()),
                    desktop_runtime::CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let window_runtime = runtime.clone();
        let vault = directory.path().to_path_buf();
        let (note_window, cx) = cx.add_window_view(|window, cx| {
            crate::note_window::NoteWindow::new(
                window_runtime,
                open_session,
                vault,
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        settle(cx, &|cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        note_window.update(cx, |win, cx| {
            win.note()
                .update(cx, |note, cx| note.select_transcript_tab(cx));
        });
        settle(cx, &|cx| {
            note_window.read_with(cx, |win, cx| {
                win.note()
                    .read(cx)
                    .transcript()
                    .is_some_and(|t| !t.read(cx).segments.is_empty())
            })
        });
        let transcript =
            note_window.read_with(cx, |win, cx| win.note().read(cx).transcript().unwrap());
        transcript.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            transcript.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = transcript.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = transcript.read_with(cx, |view, _| view.editors[&id].input.clone());

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Hi there Good morning".into(), cx);
                input.buffer.move_to("Hi there ".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(transcript.read_with(cx, |view, _| view.picker.is_some()));

        let flush = note_window.update(cx, |win, cx| win.flush(true, cx));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done.clone();
        cx.spawn(|_| async move {
            flush.await.unwrap();
            done_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .detach();
        settle(cx, &|_| done.load(std::sync::atomic::Ordering::SeqCst));

        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        let cues: Vec<(&str, &str, i64, i64)> = persisted
            .iter()
            .map(|word| {
                (
                    word.id.as_str(),
                    word.text.as_str(),
                    word.start_ms,
                    word.end_ms,
                )
            })
            .collect();
        assert_eq!(
            cues,
            [
                ("c0", "Hi there", 0, 1000),
                ("c1", "Good morning", 1500, 2500),
            ]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: an earlier speaker-assignment save reply must not close a newer split
    /// preview or a reopened picker for the same segment.
    #[gpui::test]
    fn earlier_speaker_assignment_reply_does_not_close_newer_split_preview_or_reopened_picker(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Picker Ownership')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"a0","text":"First","start_ms":0,"end_ms":100,"channel":0},
              {"id":"b0","text":"Second","start_ms":200,"end_ms":300,"channel":1},
              {"id":"b1","text":" turn","start_ms":300,"end_ms":400,"channel":1}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 2)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 2)
        });

        let (seg_a_id, seg_a_targets, seg_b_id, seg_b_input) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let row_a = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("a0")))
                .unwrap();
            let row_b = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("b0")))
                .unwrap();
            (
                row_a.id.clone(),
                speakers::Target::for_row(row_a, &view.word_transcripts, None),
                row_b.id.clone(),
                view.editors[&row_b.id].input.clone(),
            )
        });

        // 1. Confirm Segment A's header assignment while blocked, dismiss it, and open a split
        // preview on Segment B. When A's save completes, B's split preview must remain open.
        let (release_a, held_a) = futures::channel::oneshot::channel::<()>();
        let blocker_a = runtime
            .submit(move |_| async move {
                let _ = held_a.await;
                Ok(())
            })
            .unwrap();
        view.update_in(cx, |view, window, cx| {
            view.open_picker(seg_a_id.clone(), seg_a_targets.clone(), window, cx);
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("alice".into()));
            view.confirm_speaker(cx);
            view.dismiss_picker(false, window, cx);
        });
        cx.update(|window, cx| {
            seg_b_input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Edited turn".into(), cx);
                input.buffer.move_to("Edited ".len(), false);
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(view.read_with(cx, |view, _| {
            view.picker
                .as_ref()
                .is_some_and(|picker| picker.is_split_for(&seg_b_id))
        }));

        release_a.send(()).unwrap();
        futures::executor::block_on(blocker_a.receive()).unwrap();
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.segments.iter().any(|seg| {
                    seg.words.iter().any(|w| w.id.as_deref() == Some("a0"))
                        && seg.speaker_label == "Alice"
                })
            })
        });
        view.read_with(cx, |view, _| {
            assert!(
                view.picker
                    .as_ref()
                    .is_some_and(|picker| picker.is_split_for(&seg_b_id)),
                "earlier assignment reply must not close segment B's split preview"
            );
        });
        assert!(
            stored_words(&runtime).contains("Second"),
            "segment B's unconfirmed split draft must not have been prematurely saved"
        );

        // 2. Confirm Segment A's header assignment while blocked, dismiss it, and reopen Segment A's
        // header picker (same segment ID, new picker instance). Completion must leave it open.
        let (seg_a2_id, seg_a2_targets) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let row_a = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("a0")))
                .unwrap();
            (
                row_a.id.clone(),
                speakers::Target::for_row(row_a, &view.word_transcripts, None),
            )
        });
        let (release_reopen, held_reopen) = futures::channel::oneshot::channel::<()>();
        let blocker_reopen = runtime
            .submit(move |_| async move {
                let _ = held_reopen.await;
                Ok(())
            })
            .unwrap();
        view.update_in(cx, |view, window, cx| {
            view.open_picker(seg_a2_id.clone(), seg_a2_targets.clone(), window, cx);
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
            view.dismiss_picker(false, window, cx);
            view.open_picker(seg_a2_id.clone(), seg_a2_targets.clone(), window, cx);
        });
        release_reopen.send(()).unwrap();
        futures::executor::block_on(blocker_reopen.receive()).unwrap();
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.segments.iter().any(|seg| {
                    seg.words.iter().any(|w| w.id.as_deref() == Some("a0"))
                        && seg.speaker_label == "Bob"
                })
            })
        });
        view.read_with(cx, |view, _| {
            assert!(
                view.picker
                    .as_ref()
                    .is_some_and(|picker| picker.is_segment_header(&seg_a2_id)),
                "earlier assignment reply must not close a reopened picker for the same segment"
            );
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: when two views open the same transcript, confirming a split in one view
    /// invalidates an open split preview in the other view rather than applying stale text over
    /// modified word records; pending local drafts are preserved for a fresh preview.
    #[gpui::test]
    fn concurrent_view_split_rejects_stale_preview_and_keeps_draft_until_fresh_preview(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Dual Views')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );

        let rt1 = runtime.clone();
        let window1 = cx.add_window(|_, cx| TranscriptView::new(rt1, SessionId("s".into()), cx));
        let rt2 = runtime.clone();
        let window2 = cx.add_window(|_, cx| TranscriptView::new(rt2, SessionId("s".into()), cx));
        let view1 = window1.update(cx, |_, _, cx| cx.entity()).unwrap();
        let view2 = window2.update(cx, |_, _, cx| cx.entity()).unwrap();

        let any_window1: gpui::AnyWindowHandle = window1.into();
        let any_window2: gpui::AnyWindowHandle = window2.into();
        let settle_both =
            |cx: &mut gpui::TestAppContext, done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
                for _ in 0..400 {
                    cx.update_window(any_window1, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.update_window(any_window2, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.run_until_parked();
                    if done(cx) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                panic!("dual-view transcript test did not settle");
            };

        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| v.segments.len() == 1)
                && view2.read_with(cx, |v, _| v.segments.len() == 1)
        });
        view1.update(cx, |v, cx| v.set_edit_mode(true, cx));
        view2.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| v.editors.len() == 1)
                && view2.read_with(cx, |v, _| v.editors.len() == 1)
        });
        let id = view1.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());

        // 1. View 2 previews `Hello w|orld`, then View 1 confirms `Hello wor|ld` (Bob).
        // Confirming View 2's stale preview must be rejected without saving `Hello w`, `orld`, `ld`.
        let input2 = view2.read_with(cx, |v, _| v.editors[&id].input.clone());
        input2.update(cx, |input, _| input.buffer.move_to("Hello w".len(), false));
        window2
            .update(cx, |view, window, cx| {
                view.begin_split(&id, window, cx);
            })
            .unwrap();
        assert!(view2.read_with(cx, |v, _| v.picker.is_some()));

        let input1 = view1.read_with(cx, |v, _| v.editors[&id].input.clone());
        input1.update(cx, |input, _| {
            input.buffer.move_to("Hello wor".len(), false)
        });
        window1
            .update(cx, |view, window, cx| {
                view.begin_split(&id, window, cx);
                view.picker.as_mut().unwrap().selected =
                    Some(speakers::Choice::Person("bob".into()));
                view.confirm_speaker(cx);
            })
            .unwrap();
        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.segments.len() == 2
            }) && view2.read_with(cx, |v, _| v.segments.len() == 2)
        });

        view2.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("alice".into()));
            view.confirm_speaker(cx);
        });
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.picker.is_none() && v.error.is_some()
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello", "wor", "ld"]
        );
        view2.read_with(cx, |view, cx| {
            assert_eq!(view.editors[&id].input.read(cx).buffer.text, "Hello wor");
        });

        // 2. View 2 edits `"Hello wor"` -> `"Hi wor"` (unsaved) and previews `Hi |wor`, while
        // View 1 splits `Hello w|or` (Alice). View 2's stale preview must reject, close the stale
        // preview, and preserve View 2's draft `"Hi wor"`; a fresh preview after adjusting the
        // draft succeeds.
        view2.update(cx, |v, _| v.error = None);
        let input2 = view2.read_with(cx, |v, _| v.editors[&id].input.clone());
        input2.update(cx, |input, cx| {
            input.set_text("Hi wor".into(), cx);
            input.buffer.move_to("Hi ".len(), false);
        });
        window2
            .update(cx, |view, window, cx| {
                view.begin_split(&id, window, cx);
            })
            .unwrap();
        let input1 = view1.read_with(cx, |v, _| v.editors[&id].input.clone());
        input1.update(cx, |input, _| input.buffer.move_to("Hello w".len(), false));
        window1
            .update(cx, |view, window, cx| {
                view.begin_split(&id, window, cx);
                view.picker.as_mut().unwrap().selected =
                    Some(speakers::Choice::Person("alice".into()));
                view.confirm_speaker(cx);
            })
            .unwrap();
        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.segments.len() == 3
            }) && view2.read_with(cx, |v, _| v.segments.len() == 3)
        });

        view2.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.picker.is_none() && v.error.is_some()
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello", "w", "or", "ld"]
        );
        view2.read_with(cx, |view, cx| {
            let editor = &view.editors[&id];
            assert_eq!(
                editor.input.read(cx).buffer.text,
                "Hi wor",
                "stale split conflict must preserve the user's unsaved draft"
            );
            assert_eq!(editor.source_conflict, Some(SourceConflict::Changed));
        });

        // Retrying without reconciling the draft must not attach the shortened source words
        // or restore `"or"` back under Speaker 1.
        view2.update(cx, |v, _| v.error = None);
        window2
            .update(cx, |view, window, cx| {
                view.begin_split(&id, window, cx);
            })
            .unwrap();
        view2.read_with(cx, |view, cx| {
            assert!(
                view.picker.is_none(),
                "unreconciled stale draft must not open a fresh split preview"
            );
            assert!(view.error.is_some());
            assert_eq!(view.editors[&id].input.read(cx).buffer.text, "Hi wor");
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hello", "w", "or", "ld"]
        );

        // Adjusting the draft and explicitly reconciling rebases onto the updated source words,
        // allowing a fresh split preview to succeed cleanly.
        let input2 = view2.read_with(cx, |v, _| v.editors[&id].input.clone());
        input2.update(cx, |input, cx| {
            input.set_text("Hi w".into(), cx);
            input.buffer.move_to("Hi ".len(), false);
        });
        window2
            .update(cx, |view, window, cx| {
                assert!(view.reconcile_editor(&id, cx));
                view.begin_split(&id, window, cx);
                view.picker.as_mut().unwrap().selected =
                    Some(speakers::Choice::Person("bob".into()));
                view.confirm_speaker(cx);
            })
            .unwrap();
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.segments.len() == 4
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Hi", "w", "or", "ld"]
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: a dirty draft must stay bound to the source words it incorporated rather
    /// than silently attaching newer concurrent edits from another view, while an unrelated
    /// revision bump on another segment with unchanged source words still allows splitting.
    #[gpui::test]
    fn dirty_draft_blocks_split_after_concurrent_segment_edit_but_allows_unrelated_revision_bump(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Dual Edit')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 2000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0},
              {"id":"w2","text":"Later","start_ms":500,"end_ms":600,"channel":1},
              {"id":"w3","text":" turn","start_ms":600,"end_ms":700,"channel":1}
            ]')"#,
        );

        let rt1 = runtime.clone();
        let window1 = cx.add_window(|_, cx| TranscriptView::new(rt1, SessionId("s".into()), cx));
        let rt2 = runtime.clone();
        let window2 = cx.add_window(|_, cx| TranscriptView::new(rt2, SessionId("s".into()), cx));
        let view1 = window1.update(cx, |_, _, cx| cx.entity()).unwrap();
        let view2 = window2.update(cx, |_, _, cx| cx.entity()).unwrap();
        let any_window1: gpui::AnyWindowHandle = window1.into();
        let any_window2: gpui::AnyWindowHandle = window2.into();
        let settle_both =
            |cx: &mut gpui::TestAppContext, done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
                for _ in 0..400 {
                    cx.update_window(any_window1, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.update_window(any_window2, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.run_until_parked();
                    if done(cx) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                panic!("dual-view dirty draft test did not settle");
            };

        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| v.segments.len() == 2)
                && view2.read_with(cx, |v, _| v.segments.len() == 2)
        });
        view1.update(cx, |v, cx| v.set_edit_mode(true, cx));
        view2.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle_both(cx, &|cx| {
            view1.read_with(cx, |v, _| v.editors.len() == 2)
                && view2.read_with(cx, |v, _| v.editors.len() == 2)
        });
        let seg1_id = view1.read_with(cx, |v, _| v.segments[0].id.clone());
        let seg2_id = view1.read_with(cx, |v, _| v.segments[1].id.clone());

        // 1. View B edits `Hello world` -> `Hello earth` (unsaved). View A saves `Greetings world`.
        // View B must preserve `Hello earth`, refuse to split or save over `Greetings`, and keep
        // `Greetings world` intact in SQLite.
        let b_seg1_input = view2.read_with(cx, |v, _| v.editors[&seg1_id].input.clone());
        b_seg1_input.update(cx, |input, cx| {
            input.set_text("Hello earth".into(), cx);
            input.buffer.move_to("Hello ".len(), false);
        });
        let a_seg1_input = view1.read_with(cx, |v, _| v.editors[&seg1_id].input.clone());
        view1.update(cx, |view, cx| {
            a_seg1_input.update(cx, |input, cx| input.set_text("Greetings world".into(), cx));
            view.commit(&seg1_id, cx);
        });
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.editors[&seg1_id].source_conflict == Some(SourceConflict::Changed)
            })
        });

        window2
            .update(cx, |view, window, cx| {
                view.begin_split(&seg1_id, window, cx);
                view.commit(&seg1_id, cx);
            })
            .unwrap();
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        view2.read_with(cx, |view, cx| {
            assert!(view.picker.is_none());
            assert_eq!(
                view.editors[&seg1_id].input.read(cx).buffer.text,
                "Hello earth"
            );
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Greetings", "world", "Later", " turn"]
        );

        // 2. Unrelated revision bump: View B has dirty draft `Later next` on Segment 2 while
        // View A saves an edit on Segment 1. Segment 2's source words are unchanged, so View B
        // can still split `next` to Bob without false conflict.
        let b_seg2_input = view2.read_with(cx, |v, _| v.editors[&seg2_id].input.clone());
        b_seg2_input.update(cx, |input, cx| {
            input.set_text("Later next".into(), cx);
            input.buffer.move_to("Later ".len(), false);
        });
        view1.update(cx, |view, cx| {
            a_seg1_input.update(cx, |input, cx| input.set_text("Welcome world".into(), cx));
            view.commit(&seg1_id, cx);
        });
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.segments[0].text == "Welcome world" && v.transcript_revisions["t"] >= 2
            })
        });

        view2.read_with(cx, |v, _| {
            assert_eq!(v.editors[&seg2_id].source_conflict, None);
        });
        window2
            .update(cx, |view, window, cx| {
                view.begin_split(&seg2_id, window, cx);
                view.picker.as_mut().unwrap().selected =
                    Some(speakers::Choice::Person("bob".into()));
                view.confirm_speaker(cx);
            })
            .unwrap();
        settle_both(cx, &|cx| {
            view2.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.segments.len() == 3
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>(),
            ["Welcome", "world", "Later", "next"]
        );
        view2.read_with(cx, |v, _| {
            assert_eq!(v.segments[2].speaker_label, "Bob");
            assert_eq!(v.segments[2].text, "next");
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: when another view's split removes the row holding an unconfirmed split
    /// preview and dirty draft, the invisible preview must be invalidated immediately while the
    /// draft stays available for recovery and close/blur/autosave must never flush it against the
    /// obsolete word IDs.
    #[gpui::test]
    fn removed_row_invalidates_unconfirmed_split_preview_and_blocks_obsolete_flush(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Removed Row Flush')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );

        let rt1 = runtime.clone();
        let window_a = cx.add_window(|_, cx| TranscriptView::new(rt1, SessionId("s".into()), cx));
        let view_a = window_a.update(cx, |_, _, cx| cx.entity()).unwrap();

        let open_session = futures::executor::block_on(
            runtime
                .open_session(
                    SessionId("s".into()),
                    desktop_runtime::CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let rt2 = runtime.clone();
        let vault = directory.path().to_path_buf();
        let window_b = cx.add_window(|window, cx| {
            crate::note_window::NoteWindow::new(
                rt2,
                open_session,
                vault,
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let note_window_b = window_b.update(cx, |_, _, cx| cx.entity()).unwrap();

        let any_a: gpui::AnyWindowHandle = window_a.into();
        let any_b: gpui::AnyWindowHandle = window_b.into();
        let settle_both =
            |cx: &mut gpui::TestAppContext, done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
                for _ in 0..400 {
                    cx.update_window(any_a, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.update_window(any_b, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    cx.run_until_parked();
                    if done(cx) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                panic!("removed-row flush test did not settle");
            };

        settle_both(cx, &|cx| {
            view_a.read_with(cx, |v, _| v.segments.len() == 1)
                && note_window_b.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        note_window_b.update(cx, |win, cx| {
            win.note()
                .update(cx, |note, cx| note.select_transcript_tab(cx));
        });
        settle_both(cx, &|cx| {
            note_window_b.read_with(cx, |win, cx| {
                win.note()
                    .read(cx)
                    .transcript()
                    .is_some_and(|t| t.read(cx).segments.len() == 1)
            })
        });
        let view_b =
            note_window_b.read_with(cx, |win, cx| win.note().read(cx).transcript().unwrap());
        view_a.update(cx, |v, cx| v.set_edit_mode(true, cx));
        view_b.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle_both(cx, &|cx| {
            view_a.read_with(cx, |v, _| v.editors.len() == 1)
                && view_b.read_with(cx, |v, _| v.editors.len() == 1)
        });
        let old_id = view_b.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());

        // View B edits `Hello world` -> `Hello earth` and opens a split preview.
        let b_input = view_b.read_with(cx, |v, _| v.editors[&old_id].input.clone());
        b_input.update(cx, |input, cx| {
            input.set_text("Hello earth".into(), cx);
            input.buffer.move_to("Hello ".len(), false);
        });
        window_b
            .update(cx, |_, window, cx| {
                view_b.update(cx, |view, cx| view.begin_split(&old_id, window, cx));
            })
            .unwrap();
        assert!(view_b.read_with(cx, |v, _| v.picker.is_some()));

        // View A splits `Hell|o world` and assigns the tail to Bob, removing `old_id`.
        let a_input = view_a.read_with(cx, |v, _| v.editors[&old_id].input.clone());
        a_input.update(cx, |input, _| input.buffer.move_to("Hell".len(), false));
        window_a
            .update(cx, |view, window, cx| {
                view.begin_split(&old_id, window, cx);
                view.picker.as_mut().unwrap().selected =
                    Some(speakers::Choice::Person("bob".into()));
                view.confirm_speaker(cx);
            })
            .unwrap();
        settle_both(cx, &|cx| {
            view_a.read_with(cx, |v, _| {
                v.pending_splits.is_empty() && v.segments.len() == 2
            }) && view_b.read_with(cx, |v, _| {
                v.segments.len() == 2 && !v.segments.iter().any(|s| s.id == old_id)
            })
        });

        // View B's unconfirmed preview must be invalidated while keeping the draft for recovery.
        view_b.read_with(cx, |v, cx| {
            assert!(
                v.picker.is_none(),
                "disappeared row must invalidate preview"
            );
            let editor = v
                .editors
                .get(&old_id)
                .expect("disappeared row must keep draft available for recovery");
            assert_eq!(editor.source_conflict, Some(SourceConflict::Removed));
            assert_eq!(editor.input.read(cx).buffer.text, "Hello earth");
        });

        // Blur/commit, leaving edit mode, and NoteWindow::flush must not write against the
        // obsolete word IDs, and flush must report Conflict so close pauses with draft retained.
        view_b.update(cx, |v, cx| {
            v.commit(&old_id, cx);
            v.set_edit_mode(false, cx);
        });
        let flush = note_window_b.update(cx, |win, cx| win.flush(true, cx));
        let flush_result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = flush_result.clone();
        cx.spawn(|_| async move {
            *slot.lock().unwrap() = Some(flush.await);
        })
        .detach();
        settle_both(cx, &|_| flush_result.lock().unwrap().is_some());
        assert!(matches!(
            flush_result.lock().unwrap().as_ref().unwrap(),
            Err(desktop_runtime::ServiceError::Conflict)
        ));
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| (w.text.as_str(), w.id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Hell", "w0"),
                ("o", persisted[1].id.as_str()),
                ("world", "w1"),
            ]
        );

        // Dismissing the recovery draft lets NoteWindow::flush succeed cleanly.
        note_window_b.update(cx, |win, cx| win.resume(cx));
        view_b.update(cx, |v, cx| v.discard_editor_draft(&old_id, cx));
        let clean_flush = note_window_b.update(cx, |win, cx| win.flush(true, cx));
        let clean_result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let clean_slot = clean_result.clone();
        cx.spawn(|_| async move {
            *clean_slot.lock().unwrap() = Some(clean_flush.await);
        })
        .detach();
        settle_both(cx, &|_| clean_result.lock().unwrap().is_some());
        assert!(clean_result.lock().unwrap().as_ref().unwrap().is_ok());

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: deleting a word, letting autosave empty its cue, and pressing Undo must
    /// restore that word back into its original timed record instead of merging it into a neighbor.
    #[gpui::test]
    fn delete_autosave_and_undo_restores_word_to_original_timed_record(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Undo Timestamps')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 2000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w1","text":" world","start_ms":1000,"end_ms":1200,"channel":0}
            ]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.segments.len() == 1)
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());

        // Focus editor, select " world", and delete it through the input so undo history records it.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.buffer.move_to("Hello".len(), false);
                input.buffer.move_to("Hello world".len(), true);
                cx.notify();
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("backspace");
        assert_eq!(
            input.read_with(cx, |input, _| input.buffer.text.clone()),
            "Hello"
        );

        // Wait for 800 ms autosave to empty w1.
        cx.executor().advance_clock(Duration::from_millis(850));
        settle(cx, &|_| {
            let words: Vec<crate::meeting::model::Word> =
                serde_json::from_str(&stored_words(&runtime)).unwrap();
            words[0].text == "Hello" && words[1].text.is_empty()
        });

        // Undo the deletion and wait for autosave again: "world" must return to w1 (1000..1200 ms).
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(
            input.read_with(cx, |input, _| input.buffer.text.clone()),
            "Hello world"
        );
        cx.executor().advance_clock(Duration::from_millis(850));
        settle(cx, &|_| {
            let words: Vec<crate::meeting::model::Word> =
                serde_json::from_str(&stored_words(&runtime)).unwrap();
            words[0].text == "Hello" && words[1].text == "world"
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms, w.end_ms))
                .collect::<Vec<_>>(),
            [("w0", "Hello", 0, 200), ("w1", "world", 1000, 1200)]
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: selecting a substring inside a speaker's word and confirming that same
    /// speaker in the split picker must preserve the original word without inserting spaces,
    /// while still saving any pending text edits.
    #[gpui::test]
    fn choosing_current_speaker_in_split_picker_preserves_word_and_saves_pending_edits(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Same Speaker Split')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, speaker_hints_json)
            VALUES (
              't', 's', 0, 1000,
              '[{"id":"w0","text":"Hello","start_ms":0,"end_ms":200,"channel":0},{"id":"w1","text":" world","start_ms":200,"end_ms":500,"channel":0}]',
              '[{"id":"w0:user_speaker_assignment:segment","word_id":"w0","type":"user_speaker_assignment","value":"{\"human_id\":\"bob\",\"scope\":\"segment\",\"word_ids\":[\"w0\",\"w1\"],\"extend_to_adjacent\":false}"}]'
            )"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.segments.len() == 1 && view.segments[0].speaker_label == "Bob"
            })
        });
        view.update(cx, |view, cx| view.set_edit_mode(true, cx));
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.editors.len() == 1)
        });
        let id = view.read_with(cx, |view, _| view.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());

        // 1. Select "or" inside Bob's "world" and choose Bob -> no fragmentation ("w or ld").
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.buffer.move_to("Hello w".len(), false);
                input.buffer.move_to("Hello wor".len(), true);
                cx.notify();
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none() && view.pending_splits.is_empty() && view.editors.len() == 1
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| (w.id.as_str(), w.text.trim()))
                .collect::<Vec<_>>(),
            [("w0", "Hello"), ("w1", "world")]
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.segments.len(), 1);
            assert_eq!(view.segments[0].text, "Hello world");
        });

        // 2. Edit "Hello world" -> "Hi world", select "or", and choose Bob -> saves "Hi" without
        // fragmenting "world".
        let input = view.read_with(cx, |view, _| view.editors[&id].input.clone());
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text("Hi world".into(), cx);
                input.buffer.move_to("Hi w".len(), false);
                input.buffer.move_to("Hi wor".len(), true);
                cx.notify();
            });
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |view, cx| {
            view.picker.as_mut().unwrap().selected = Some(speakers::Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none()
                    && view.pending_splits.is_empty()
                    && view.segments[0].text == "Hi world"
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| (w.id.as_str(), w.text.trim()))
                .collect::<Vec<_>>(),
            [("w0", "Hi"), ("w1", "world")]
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: closing a standalone note window while a conflicted transcript draft is
    /// hidden on another tab or in read mode must switch back to the Transcript tab and surface
    /// the recovery UI instead of silently refusing to close.
    #[gpui::test]
    fn closing_note_window_from_other_tab_or_read_mode_reveals_conflicted_transcript_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Hidden Conflict Close')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );

        let rt_a = runtime.clone();
        let window_a = cx.add_window(|_, cx| TranscriptView::new(rt_a, SessionId("s".into()), cx));
        let view_a = window_a.update(cx, |_, _, cx| cx.entity()).unwrap();

        let open_session = futures::executor::block_on(
            runtime
                .open_session(
                    SessionId("s".into()),
                    desktop_runtime::CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let rt_b = runtime.clone();
        let vault = directory.path().to_path_buf();
        let window_b = cx.add_window(|window, cx| {
            crate::note_window::NoteWindow::new(
                rt_b,
                open_session,
                vault,
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let note_window_b = window_b.update(cx, |_, _, cx| cx.entity()).unwrap();
        let any_a: gpui::AnyWindowHandle = window_a.into();
        let any_b: gpui::AnyWindowHandle = window_b.into();
        let settle_both =
            |cx: &mut gpui::TestAppContext, done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
                for _ in 0..400 {
                    let _ = cx.update_window(any_a, |_, window, cx| window.draw(cx).clear(cx));
                    let _ = cx.update_window(any_b, |_, window, cx| window.draw(cx).clear(cx));
                    cx.run_until_parked();
                    if done(cx) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("hidden conflict close test did not settle");
            };

        settle_both(cx, &|cx| {
            view_a.read_with(cx, |v, _| v.segments.len() == 1)
                && note_window_b.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        note_window_b.update(cx, |win, cx| {
            win.note()
                .update(cx, |note, cx| note.select_transcript_tab(cx));
        });
        settle_both(cx, &|cx| {
            note_window_b.read_with(cx, |win, cx| {
                win.note()
                    .read(cx)
                    .transcript()
                    .is_some_and(|t| t.read(cx).segments.len() == 1)
            })
        });
        let view_b =
            note_window_b.read_with(cx, |win, cx| win.note().read(cx).transcript().unwrap());
        view_a.update(cx, |v, cx| v.set_edit_mode(true, cx));
        view_b.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle_both(cx, &|cx| {
            view_a.read_with(cx, |v, _| v.editors.len() == 1)
                && view_b.read_with(cx, |v, _| v.editors.len() == 1)
        });
        let seg_id = view_b.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());

        // View B drafts a local edit, then view A concurrently commits a different edit.
        let b_input = view_b.read_with(cx, |v, _| v.editors[&seg_id].input.clone());
        b_input.update(cx, |input, cx| input.set_text("Hello earth".into(), cx));
        let a_input = view_a.read_with(cx, |v, _| v.editors[&seg_id].input.clone());
        view_a.update(cx, |v, cx| {
            a_input.update(cx, |input, cx| input.set_text("Greetings world".into(), cx));
            v.commit(&seg_id, cx);
        });
        settle_both(cx, &|cx| {
            view_b.read_with(cx, |v, _| {
                v.editors[&seg_id].source_conflict == Some(SourceConflict::Changed)
            })
        });

        // Exit edit mode and switch to Memos so the conflicted transcript draft is hidden.
        view_b.update(cx, |v, cx| v.set_edit_mode(false, cx));
        note_window_b.update(cx, |win, cx| {
            win.note().update(cx, |note, cx| note.select_memos_tab(cx));
        });
        settle_both(cx, &|cx| {
            note_window_b.read_with(cx, |win, cx| {
                !win.note().read(cx).is_transcript_tab_selected()
            }) && view_b.read_with(cx, |v, _| !v.edit_mode())
        });

        // Attempting to close must pause, reveal the Transcript tab, and re-enter edit mode
        // with the conflict bar visible.
        window_b
            .update(cx, |win, window, cx| win.close_for_test(window, cx))
            .unwrap();
        settle_both(cx, &|cx| {
            note_window_b.read_with(cx, |win, cx| {
                !win.status().is_empty() && win.note().read(cx).is_transcript_tab_selected()
            }) && view_b.read_with(cx, |v, _| v.edit_mode())
        });
        assert!(cx.update(|cx| cx.windows().contains(&any_b)));
        {
            let mut visual = gpui::VisualTestContext::from_window(any_b, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            assert!(
                visual.debug_bounds("transcript-conflict-bar-0").is_some(),
                "close conflict must surface the inline conflict recovery bar"
            );
        }

        // Even after leaving edit mode again, the conflict bar stays visible in read mode.
        view_b.update(cx, |v, cx| v.set_edit_mode(false, cx));
        {
            let mut visual = gpui::VisualTestContext::from_window(any_b, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            assert!(
                visual.debug_bounds("transcript-conflict-bar-0").is_some(),
                "conflicted draft must remain visible even out of edit mode"
            );
            let latest_btn = visual
                .debug_bounds("transcript-conflict-latest-0")
                .expect("Use latest button must be clickable");
            visual.simulate_click(latest_btn.center(), gpui::Modifiers::none());
        }
        settle_both(cx, &|cx| view_b.read_with(cx, |v, _| v.editors.is_empty()));

        // Now closing the window succeeds and removes it.
        window_b
            .update(cx, |win, window, cx| win.close_for_test(window, cx))
            .unwrap();
        settle_both(cx, &|cx| !cx.update(|cx| cx.windows().contains(&any_b)));

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: once a view has saved at revision 1, a missing transcript row in the
    /// watch snapshot means the transcript was deleted (not lagging at revision 0), whereas a
    /// present transcript row at revision 0 is lagging and preserves the open split preview.
    #[gpui::test]
    fn deleted_transcript_after_revision_bump_invalidates_split_and_marks_removed(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Deleted Transcript Revision')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| TranscriptView::new(rt, SessionId("s".into()), cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.segments.len() == 1));
        view.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.editors.len() == 1));
        let seg_id = view.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |v, _| v.editors[&seg_id].input.clone());

        // 1. Save an edit at revision 1 so `editor.source_revision == 1`.
        view.update(cx, |v, cx| {
            input.update(cx, |input, cx| input.set_text("Hello there".into(), cx));
            v.commit(&seg_id, cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.editors[&seg_id].source_revision >= 1
                    && v.transcript_revisions.get("t").copied() == Some(1)
            })
        });

        // 2. Make another unsaved edit and open a split preview.
        input.update(cx, |input, cx| {
            input.set_text("Hello friend".into(), cx);
            input.buffer.move_to("Hello ".len(), false);
        });
        cx.update(|window, cx| {
            view.update(cx, |v, cx| v.begin_split(&seg_id, window, cx));
        });
        assert!(view.read_with(cx, |v, _| v.picker.is_some()));

        // 3. A lagging watch snapshot (transcript present at revision 0 < source_revision 1) must
        // keep the split preview and not mark the editor Removed.
        view.update(cx, |v, cx| {
            let saved_segments = std::mem::take(&mut v.segments);
            v.transcript_revisions.insert(Arc::from("t"), 0);
            v.sync_editors(cx);
            assert!(
                v.picker.is_some(),
                "older present watch revision must not invalidate split preview"
            );
            assert_eq!(v.editors[&seg_id].source_conflict, None);
            v.segments = saved_segments;
            v.transcript_revisions.insert(Arc::from("t"), 1);
            v.sync_editors(cx);
        });

        // 4. Clearing the transcript removes 't' from the watch snapshot; sync_editors must
        // distinguish this deletion from revision 0, invalidate the split preview, and mark the
        // unsaved draft as Removed.
        futures::executor::block_on(
            TranscriptStore(runtime.clone())
                .clear(SessionId("s".into()))
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.segments.is_empty()
                    && v.picker.is_none()
                    && v.editors
                        .get(&seg_id)
                        .is_some_and(|e| e.source_conflict == Some(SourceConflict::Removed))
            })
        });
        view.read_with(cx, |v, cx| {
            assert_eq!(
                v.editors[&seg_id].input.read(cx).buffer.text,
                "Hello friend"
            );
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: clearing a segment's text to empty, starting autosave, and typing new
    /// text before the erase returns must not mark the editor as Removed when the watch snapshot
    /// reflects the editor's own empty save; the newly typed text must save cleanly.
    #[gpui::test]
    fn retyping_before_own_empty_autosave_returns_saves_without_removed_conflict(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Empty Save Retype')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":200,"channel":0}
            ]')"#,
        );

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| TranscriptView::new(rt, SessionId("s".into()), cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.segments.len() == 1));
        view.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.editors.len() == 1));
        let seg_id = view.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |v, _| v.editors[&seg_id].input.clone());

        // Clear "Hello" -> "", start the empty save, then immediately type "Hi" before it returns.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_text(String::new(), cx);
            });
            view.update(cx, |v, cx| v.commit(&seg_id, cx));
        });
        cx.simulate_keystrokes("H i");

        // Wait for the empty save to commit and its watch snapshot (with 0 segments) to arrive.
        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.segments.is_empty()
                    && v.transcript_revisions.get("t").copied().unwrap_or(0) >= 1
                    && v.editors
                        .get(&seg_id)
                        .is_some_and(|e| e.queued_saves.is_empty() && e.source_revision >= 1)
            })
        });

        // The editor must NOT be marked Removed and must keep "Hi" ready to save.
        view.read_with(cx, |v, cx| {
            let editor = &v.editors[&seg_id];
            assert_eq!(editor.source_conflict, None);
            assert_eq!(editor.input.read(cx).buffer.text, "Hi");
            assert!(v.order.contains(&seg_id));
        });
        assert!(
            cx.debug_bounds("transcript-detached-recovery").is_none(),
            "own empty save must not show detached-draft conflict recovery"
        );

        // Saving "Hi" (via the 800 ms autosave timer) must persist cleanly into SQLite.
        cx.executor().advance_clock(Duration::from_millis(850));
        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.segments.len() == 1 && v.segments[0].text == "Hi"
            })
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(persisted[0].text, "Hi");
        view.read_with(cx, |v, _| {
            assert_eq!(v.editors[&seg_id].source_conflict, None);
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: clearing the only transcript row while an unsaved draft exists must still
    /// render detached-draft recovery on the empty transcript screen, keep the Transcript tab
    /// reachable in NoteWindow, and allow dismissing the draft to unblock closing.
    #[gpui::test]
    fn clearing_only_transcript_row_renders_detached_draft_recovery_and_unblocks_close(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Empty Transcript Recovery')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":100,"channel":0},
              {"id":"w1","text":" world","start_ms":100,"end_ms":200,"channel":0}
            ]')"#,
        );

        let open_session = futures::executor::block_on(
            runtime
                .open_session(
                    SessionId("s".into()),
                    desktop_runtime::CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let rt = runtime.clone();
        let vault = directory.path().to_path_buf();
        let window = cx.add_window(|window, cx| {
            crate::note_window::NoteWindow::new(
                rt,
                open_session,
                vault,
                gpui::WeakEntity::new_invalid(),
                window,
                cx,
            )
        });
        let note_window = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        let any_window: gpui::AnyWindowHandle = window.into();
        let settle_window =
            |cx: &mut gpui::TestAppContext, done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
                for _ in 0..400 {
                    let _ = cx.update_window(any_window, |_, window, cx| window.draw(cx).clear(cx));
                    cx.run_until_parked();
                    if done(cx) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("empty transcript recovery test did not settle");
            };

        settle_window(cx, &|cx| {
            note_window.read_with(cx, |win, cx| win.is_editor_loaded(cx))
        });
        note_window.update(cx, |win, cx| {
            win.note()
                .update(cx, |note, cx| note.select_transcript_tab(cx));
        });
        settle_window(cx, &|cx| {
            note_window.read_with(cx, |win, cx| {
                win.note()
                    .read(cx)
                    .transcript()
                    .is_some_and(|t| t.read(cx).segments.len() == 1)
            })
        });
        let view = note_window.read_with(cx, |win, cx| win.note().read(cx).transcript().unwrap());
        view.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle_window(cx, &|cx| view.read_with(cx, |v, _| v.editors.len() == 1));
        let seg_id = view.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |v, _| v.editors[&seg_id].input.clone());

        // Edit the only transcript row before its first autosave, then clear the transcript.
        input.update(cx, |input, cx| input.set_text("Hello earth".into(), cx));
        futures::executor::block_on(
            TranscriptStore(runtime.clone())
                .clear(SessionId("s".into()))
                .unwrap()
                .receive(),
        )
        .unwrap();
        settle_window(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.segments.is_empty()
                    && v.editors
                        .get(&seg_id)
                        .is_some_and(|e| e.source_conflict == Some(SourceConflict::Removed))
            })
        });

        // Transcript tab stays visible even with no transcript/audio, and the empty screen renders
        // the detached-draft recovery card with Copy and Dismiss controls.
        assert!(note_window.read_with(cx, |win, cx| {
            win.note().read(cx).is_transcript_tab_selected()
        }));
        {
            let mut visual = gpui::VisualTestContext::from_window(any_window, cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
            assert!(
                visual
                    .debug_bounds("transcript-detached-recovery")
                    .is_some(),
                "empty transcript screen must render detached-draft recovery UI"
            );
            assert!(visual.debug_bounds("transcript-detached-copy-0").is_some());
            let dismiss_btn = visual
                .debug_bounds("transcript-detached-dismiss-0")
                .expect("Dismiss button must render on empty transcript recovery UI");

            // Clicking Dismiss clears the detached draft and lets NoteWindow close cleanly.
            visual.simulate_click(dismiss_btn.center(), gpui::Modifiers::none());
        }
        settle_window(cx, &|cx| view.read_with(cx, |v, _| v.editors.is_empty()));
        window
            .update(cx, |win, window, cx| win.close_for_test(window, cx))
            .unwrap();
        settle_window(cx, &|cx| {
            !cx.update(|cx| cx.windows().contains(&any_window))
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    /// Regression test: queuing `Hello earth today`, `Hello today`, `Hello earth today`, and
    /// `Hi earth today` while prior save replies are still pending must advance the cue baseline
    /// identically across actual writes and replay projections so the editor's own committed
    /// state is never rejected as a conflict, while external edits still trigger a conflict.
    #[gpui::test]
    fn rapid_queued_saves_reusing_edited_cue_persist_without_false_conflict(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Queued Cue Baseline')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 3000, '[
              {"id":"w0","text":"Hello","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w1","text":" world","start_ms":1000,"end_ms":1200,"channel":0},
              {"id":"w2","text":" today","start_ms":2000,"end_ms":2200,"channel":0}
            ]')"#,
        );

        let rt = runtime.clone();
        let (view, cx) =
            cx.add_window_view(|_, cx| TranscriptView::new(rt, SessionId("s".into()), cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.segments.len() == 1));
        view.update(cx, |v, cx| v.set_edit_mode(true, cx));
        settle(cx, &|cx| view.read_with(cx, |v, _| v.editors.len() == 1));
        let seg_id = view.read_with(cx, |v, _| v.editors.keys().next().unwrap().clone());
        let input = view.read_with(cx, |v, _| v.editors[&seg_id].input.clone());

        // Queue all four edits before any save reply is processed.
        view.update(cx, |v, cx| {
            for next in [
                "Hello earth today",
                "Hello today",
                "Hello earth today",
                "Hi earth today",
            ] {
                input.update(cx, |input, cx| input.set_text(next.into(), cx));
                v.commit(&seg_id, cx);
            }
            assert_eq!(v.editors[&seg_id].queued_saves.len(), 4);
        });

        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.transcript_revisions.get("t").copied().unwrap_or(0) >= 4
                    && v.editors
                        .get(&seg_id)
                        .is_some_and(|e| e.queued_saves.is_empty() && e.source_revision >= 4)
            })
        });

        view.read_with(cx, |v, _| {
            assert_eq!(v.error, None);
            let editor = &v.editors[&seg_id];
            assert_eq!(editor.source_conflict, None);
            assert_eq!(
                editor.cue_texts.get("w1").map(String::as_str),
                Some("earth")
            );
        });
        let persisted: Vec<crate::meeting::model::Word> =
            serde_json::from_str(&stored_words(&runtime)).unwrap();
        assert_eq!(
            persisted
                .iter()
                .map(|w| (w.id.as_str(), w.text.as_str(), w.start_ms))
                .collect::<Vec<_>>(),
            [
                ("w0", "Hi", 0),
                ("w1", "earth", 1000),
                ("w2", "today", 2000),
            ],
        );

        // An external write that does not match any local write must still surface a conflict.
        input.update(cx, |input, cx| input.set_text("Hey earth today".into(), cx));
        sql(
            &runtime,
            r#"UPDATE transcripts SET words_json = '[
              {"id":"w0","text":"Hi","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w1","text":"mars","start_ms":1000,"end_ms":1200,"channel":0},
              {"id":"w2","text":"today","start_ms":2000,"end_ms":2200,"channel":0}
            ]', content_revision = content_revision + 1 WHERE id = 't'"#,
        );
        settle(cx, &|cx| {
            view.read_with(cx, |v, _| {
                v.editors[&seg_id].source_conflict == Some(SourceConflict::Changed)
            })
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn transcript_view_updates_own_mic_speaker_name_when_self_contact_changes_blanks_or_clears(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::contacts::ops::{self, Field, Write};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('h-me', 'Jane Doe')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[{"id":"w1","text":"My line.","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote.","start_ms":300,"end_ms":500,"channel":1}]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));

        let wait_labels = |cx: &mut gpui::VisualTestContext, expected: [&str; 2]| {
            settle(cx, &|cx| {
                view.read_with(cx, |view, cx| {
                    let labels: Vec<String> = view
                        .rows(cx)
                        .iter()
                        .map(|row| view.row_label(row, cx).to_string())
                        .collect();
                    labels == expected
                })
            });
        };

        wait_labels(cx, ["You", "Speaker 1"]);

        futures::executor::block_on(
            ops::submit(&runtime, Write::SetSelfHuman(Some("h-me".into())))
                .unwrap()
                .receive(),
        )
        .unwrap();
        wait_labels(cx, ["Jane Doe (you)", "Speaker 1"]);
        // Only the screen marks the user; stored labels, which exports use, keep the bare name.
        view.read_with(cx, |view, _| {
            assert_eq!(view.segments[0].speaker_label, "Jane Doe");
        });

        // Blank contact name falls back to "You" instead of rendering an empty label.
        futures::executor::block_on(
            ops::submit(
                &runtime,
                Write::UpdateHuman {
                    id: "h-me".into(),
                    field: Field::Name,
                    value: "   ".into(),
                },
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        wait_labels(cx, ["You", "Speaker 1"]);

        // Restoring name updates live, then clearing "This is me" reverts to "You".
        futures::executor::block_on(
            ops::submit(
                &runtime,
                Write::UpdateHuman {
                    id: "h-me".into(),
                    field: Field::Name,
                    value: "Jane Doe".into(),
                },
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        wait_labels(cx, ["Jane Doe (you)", "Speaker 1"]);

        // A microphone shared with the room may carry anyone, so its voices nobody assigned are
        // not the user's, neither once stored nor while live.
        sql(
            &runtime,
            r#"UPDATE sessions SET metadata_json = '{"speaker_context":{"intervals":[{"start_ms":0,"end_ms":5000,"active_call":false,"calendar_call":false,"mic_isolated":false,"shared_microphone":true,"title":"","self_names":[],"participants":[]}]}}' WHERE id = 's'"#,
        );
        wait_labels(cx, ["Speaker 1", "Speaker 2"]);
        let mic_word = |id: Option<&str>, text: &str, start_ms: i64, is_final: bool| SegmentWord {
            text: text.into(),
            start_ms,
            end_ms: start_ms + 100,
            channel: ChannelProfile::DirectMic,
            is_final,
            id: id.map(Into::into),
        };
        let mut live_meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        live_meeting.segments = Arc::from([
            Arc::new(LiveTranscriptSegment {
                id: "live-stored".into(),
                key: SegmentKey {
                    channel: ChannelProfile::DirectMic,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: 0,
                end_ms: 600,
                text: "My line. Still".into(),
                words: vec![
                    mic_word(Some("w1"), "My line.", 0, true),
                    mic_word(None, "Still", 500, false),
                ],
            }),
            Arc::new(LiveTranscriptSegment {
                id: "live-new".into(),
                key: SegmentKey {
                    channel: ChannelProfile::DirectMic,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: 2000,
                end_ms: 2100,
                text: "Someone".into(),
                words: vec![mic_word(None, "Someone", 2000, true)],
            }),
        ]);
        view.read_with(cx, |view, cx| {
            let labels: Vec<String> = view
                .merge_rows(Some(&live_meeting))
                .iter()
                .map(|row| view.row_label(row, cx).to_string())
                .collect();
            assert!(
                labels.iter().all(|label| !label.contains("(you)")),
                "{labels:?}"
            );
        });
        sql(
            &runtime,
            "UPDATE sessions SET metadata_json = '{}' WHERE id = 's'",
        );
        wait_labels(cx, ["Jane Doe (you)", "Speaker 1"]);

        futures::executor::block_on(
            ops::submit(&runtime, Write::SetSelfHuman(None))
                .unwrap()
                .receive(),
        )
        .unwrap();
        wait_labels(cx, ["You", "Speaker 1"]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn live_microphone_words_take_the_label_their_interval_stores(cx: &mut gpui::TestAppContext) {
        use crate::workspace::contacts::ops::{self, Write};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Sync')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('h-me', 'Jane Doe')",
        );
        futures::executor::block_on(
            ops::submit(&runtime, Write::SetSelfHuman(Some("h-me".into())))
                .unwrap()
                .receive(),
        )
        .unwrap();
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 10000, 13000, '[{"id":"w1","text":"First.","start_ms":0,"end_ms":100,"channel":0}]')"#,
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        let labels = |view: &TranscriptView, live: Option<&LiveMeeting>, cx: &App| {
            view.merge_rows(live)
                .iter()
                .map(|row| view.row_label(row, cx).to_string())
                .collect::<Vec<_>>()
        };
        let mic_word = |id: Option<&str>, text: &str, start_ms: i64, is_final: bool| SegmentWord {
            text: text.into(),
            start_ms,
            end_ms: start_ms + 100,
            channel: ChannelProfile::DirectMic,
            is_final,
            id: id.map(Into::into),
        };
        let interval = |start_ms: i64, end_ms: i64, shared: bool| {
            format!(
                r#"{{"start_ms":{start_ms},"end_ms":{end_ms},"active_call":false,"calendar_call":false,"mic_isolated":{},"shared_microphone":{shared},"title":"","self_names":[],"participants":[]}}"#,
                !shared
            )
        };

        // A headset that later hands over to a shared room microphone, and the reverse.
        for (first_shared, revision) in [(false, 1), (true, 3)] {
            sql(
                &runtime,
                format!(
                    r#"UPDATE sessions SET metadata_json = '{{"speaker_context":{{"intervals":[{},{}]}}}}' WHERE id = 's'"#,
                    interval(10000, 11000, first_shared),
                    interval(11000, 13000, !first_shared),
                ).leak(),
            );
            sql(
                &runtime,
                format!(
                    r#"UPDATE transcripts SET words_json = '[{{"id":"w1","text":"First.","start_ms":0,"end_ms":100,"channel":0}}]', content_revision = {revision} WHERE id = 't'"#
                ).leak(),
            );
            let stored_first = if first_shared {
                ["Speaker 1"]
            } else {
                ["Jane Doe (you)"]
            };
            settle(cx, &|cx| {
                view.read_with(cx, |view, cx| {
                    view.speaker_context.as_ref().is_some_and(|context| {
                        context.intervals[0].shared_microphone == first_shared
                    }) && labels(view, None, cx) == stored_first
                })
            });

            let mut live_meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
            live_meeting.segments = Arc::from([Arc::new(LiveTranscriptSegment {
                id: "live".into(),
                key: SegmentKey {
                    channel: ChannelProfile::DirectMic,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: 0,
                end_ms: 1700,
                text: "First. Second. Third".into(),
                words: vec![
                    mic_word(Some("w1"), "First.", 0, true),
                    mic_word(None, " Second.", 1500, true),
                    mic_word(None, " Third", 1600, false),
                ],
            })]);
            let live_labels = view.read_with(cx, |view, cx| labels(view, Some(&live_meeting), cx));

            sql(
                &runtime,
                format!(
                    r#"UPDATE transcripts SET words_json = '[{{"id":"w1","text":"First.","start_ms":0,"end_ms":100,"channel":0}},{{"id":"w2","text":" Second.","start_ms":1500,"end_ms":1600,"channel":0}},{{"id":"w3","text":" Third","start_ms":1600,"end_ms":1700,"channel":0}}]', content_revision = {} WHERE id = 't'"#,
                    revision + 1
                ).leak(),
            );
            let stored = if first_shared {
                ["Speaker 1", "Jane Doe (you)"]
            } else {
                ["Jane Doe (you)", "Speaker 1"]
            };
            settle(cx, &|cx| {
                view.read_with(cx, |view, cx| labels(view, None, cx) == stored)
            });
            assert_eq!(live_labels, stored, "first interval shared: {first_shared}");
        }

        // Without "This is me", a later shared microphone still never joins the headset's row.
        futures::executor::block_on(
            ops::submit(&runtime, Write::SetSelfHuman(None))
                .unwrap()
                .receive(),
        )
        .unwrap();
        sql(
            &runtime,
            format!(
                r#"UPDATE sessions SET metadata_json = '{{"speaker_context":{{"intervals":[{},{}]}}}}' WHERE id = 's'"#,
                interval(10000, 11000, false),
                interval(11000, 13000, true),
            )
            .leak(),
        );
        sql(
            &runtime,
            r#"UPDATE transcripts SET words_json = '[{"id":"w1","text":"Headset.","start_ms":0,"end_ms":100,"channel":0}]', content_revision = 5 WHERE id = 't'"#,
        );
        settle(cx, &|cx| {
            view.read_with(cx, |view, cx| {
                view.self_identity.human_id.is_none()
                    && view
                        .speaker_context
                        .as_ref()
                        .is_some_and(|context| !context.intervals[0].shared_microphone)
                    && labels(view, None, cx) == ["You"]
            })
        });
        let mic_segment = |id: &str, word: SegmentWord| {
            Arc::new(LiveTranscriptSegment {
                id: id.into(),
                key: SegmentKey {
                    channel: ChannelProfile::DirectMic,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: word.start_ms,
                end_ms: word.end_ms,
                text: word.text.clone(),
                words: vec![word],
            })
        };
        let mut live_meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        live_meeting.segments = Arc::from([
            mic_segment("live-headset", mic_word(Some("w1"), "Headset.", 0, true)),
            mic_segment("live-shared", mic_word(None, "Shared.", 1500, true)),
        ]);
        let live_labels = view.read_with(cx, |view, cx| labels(view, Some(&live_meeting), cx));
        sql(
            &runtime,
            r#"UPDATE transcripts SET words_json = '[{"id":"w1","text":"Headset.","start_ms":0,"end_ms":100,"channel":0},{"id":"w2","text":" Shared.","start_ms":1500,"end_ms":1600,"channel":0}]', content_revision = 6 WHERE id = 't'"#,
        );
        settle(cx, &|cx| {
            view.read_with(cx, |view, cx| {
                labels(view, None, cx) == ["You", "Speaker 1"]
            })
        });
        assert_eq!(live_labels, ["You", "Speaker 1"]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn transcript_view_names_remote_voices_after_the_only_other_participant(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Weekly sync')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('h-ana', 'Ana Lima'), ('h-ben', 'Ben Ortiz'), ('h-cy', 'Cy Park')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, speaker_hints_json)
            VALUES ('t', 's', 0, 4000, '[
              {"id":"w1","text":"Can you hear me?","start_ms":0,"end_ms":200,"channel":0},
              {"id":"w2","text":"Loud and clear.","start_ms":1000,"end_ms":1200,"channel":1},
              {"id":"w3","text":"Sorry, go on.","start_ms":2000,"end_ms":2200,"channel":1},
              {"id":"w4","text":"Thanks.","start_ms":3000,"end_ms":3200,"channel":1}
            ]', '[
              {"id":"w2:provider_speaker_index","word_id":"w2","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":0}"},
              {"id":"w3:provider_speaker_index","word_id":"w3","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":1}"},
              {"id":"w4:provider_speaker_index","word_id":"w4","type":"provider_speaker_index","value":"{\"channel\":1,\"speaker_index\":2}"}
            ]')"#,
        );
        sql(
            &runtime,
            "INSERT INTO session_participants (id, session_id, human_id, display_name, source) VALUES ('p-ana', 's', 'h-ana', 'Ana Lima', 'auto')",
        );
        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));
        let wait_labels = |cx: &mut gpui::VisualTestContext, expected: [&str; 4]| {
            settle(cx, &|cx| {
                view.read_with(cx, |view, cx| {
                    let labels: Vec<String> = view
                        .rows(cx)
                        .into_iter()
                        .map(|row| row.label.to_string())
                        .collect();
                    labels == expected
                })
            });
        };

        wait_labels(cx, ["You", "Ana Lima", "Ana Lima", "Ana Lima"]);

        // A speaker assigned by hand keeps that person.
        sql(
            &runtime,
            r#"UPDATE transcripts SET speaker_hints_json = json_insert(speaker_hints_json, '$[#]', json('{"id":"w4:user_speaker_assignment","word_id":"w4","type":"user_speaker_assignment","value":"{\"human_id\":\"h-cy\",\"scope\":\"speaker\",\"channel\":1,\"speaker_index\":2}"}')), content_revision = content_revision + 1 WHERE id = 't'"#,
        );
        wait_labels(cx, ["You", "Ana Lima", "Ana Lima", "Cy Park"]);

        // A second participant makes the remote voices ambiguous again.
        sql(
            &runtime,
            "INSERT INTO session_participants (id, session_id, human_id, display_name, source) VALUES ('p-ben', 's', 'h-ben', 'Ben Ortiz', 'manual')",
        );
        wait_labels(cx, ["You", "Speaker 1", "Speaker 2", "Cy Park"]);

        // A participant removed from the note no longer counts.
        sql(
            &runtime,
            "UPDATE session_participants SET source = 'excluded' WHERE id = 'p-ben'",
        );
        wait_labels(cx, ["You", "Ana Lima", "Ana Lima", "Cy Park"]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn imported_transcript_keeps_original_speaker_across_resume_live_capture_and_contact_merge(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::contacts::ops::{self, Write};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Imported Note')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES
               ('h-jane', 'Jane Doe'),
               ('h-jane-local', 'Jane Local'),
               ('h-bob', 'Bob Smith')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json, metadata_json)
            VALUES ('t-jane', 's', 0, 1000, '[{"id":"w1","text":"Jane line.","start_ms":0,"end_ms":200,"channel":0},{"id":"w2","text":"Remote.","start_ms":300,"end_ms":500,"channel":1}]', '{"self_human_id":"h-jane"}')"#,
        );
        futures::executor::block_on(
            ops::submit(&runtime, Write::SetSelfHuman(Some("h-bob".into())))
                .unwrap()
                .receive(),
        )
        .unwrap();

        let runtime_view = runtime.clone();
        let (view, cx) = cx
            .add_window_view(|_, cx| TranscriptView::new(runtime_view, SessionId("s".into()), cx));

        let wait_labels = |cx: &mut gpui::VisualTestContext, expected: &[&str]| {
            settle(cx, &|cx| {
                view.read_with(cx, |view, cx| {
                    let labels: Vec<String> = view
                        .rows(cx)
                        .into_iter()
                        .map(|row| row.label.to_string())
                        .collect();
                    labels == expected
                })
            });
        };

        wait_labels(cx, &["Jane Doe", "Speaker 1"]);

        // Resuming live capture labels the recipient's live mic turns as Bob, not Jane.
        let mut live_meeting = LiveMeeting::new(SessionId("s".into()), SessionMode::Active);
        live_meeting.segments = Arc::from([Arc::new(LiveTranscriptSegment {
            id: "live-bob".into(),
            key: SegmentKey {
                channel: ChannelProfile::DirectMic,
                speaker_index: None,
                speaker_human_id: None,
            },
            start_ms: 2000,
            end_ms: 2400,
            text: "Bob live.".into(),
            words: vec![SegmentWord {
                text: "Bob live.".into(),
                start_ms: 2000,
                end_ms: 2400,
                channel: ChannelProfile::DirectMic,
                is_final: false,
                id: None,
            }],
        })]);
        view.read_with(cx, |view, _| {
            assert_eq!(view.self_identity.human_id.as_deref(), Some("h-bob"));
            let live_labels: Vec<String> = view
                .merge_rows(Some(&live_meeting))
                .into_iter()
                .map(|row| row.label.to_string())
                .collect();
            assert_eq!(live_labels, ["Jane Doe", "Speaker 1", "Bob Smith"]);
        });

        // A newly stored transcript on the same session resolves its own mic as Bob.
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, source, started_at_ms, ended_at_ms, words_json)
            VALUES ('t-bob', 's', 'live_capture', 2000, 3000, '[{"id":"w3","text":"Bob stored.","start_ms":0,"end_ms":200,"channel":0}]')"#,
        );
        wait_labels(cx, &["Jane Doe", "Speaker 1", "Bob Smith"]);

        // Merging Jane's imported contact into a local contact updates the rendered speaker live.
        futures::executor::block_on(
            ops::submit(
                &runtime,
                Write::Merge {
                    selected: "h-jane-local".into(),
                    duplicate: "h-jane".into(),
                },
            )
            .unwrap()
            .receive(),
        )
        .unwrap();
        wait_labels(cx, &["Jane Local", "Speaker 1", "Bob Smith"]);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
