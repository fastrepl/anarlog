//! Shipping's `SpeakerAssignPopover` and `SpeakerParticipantPicker`: choose or add the person
//! who spoke a segment, for that segment or (Apply to all) every segment of that speaker.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use anlg_transcript::{ChannelProfile, SegmentKey};
use desktop_runtime::CancellationToken;
use gpui::{
    AnyElement, Context, Entity, Focusable, FontWeight, MouseButton, SharedString, Subscription,
    Window, div, prelude::*, px, svg,
};
use serde_json::{Value, json};

use super::{Row, TranscriptView};
use crate::{
    meeting::{
        model::failure,
        store::{SpeakerAssignment, SpeakerScope, SpeakerSplit, TranscriptStore},
    },
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, radius},
    },
    workspace::facehash,
};

/// The segment a speaker is chosen for.
#[derive(Clone)]
pub(super) struct Target {
    transcript: Arc<str>,
    key: SegmentKey,
    label: SharedString,
    word_ids: Vec<String>,
}

impl Target {
    /// One target per transcript represented by `row`'s words; stored words resolve through
    /// `words` and journaled live words fall back to `live_transcript`.
    pub(super) fn for_row(
        row: &Row,
        words: &HashMap<String, Arc<str>>,
        live_transcript: Option<&Arc<str>>,
    ) -> Vec<Self> {
        let mut targets: Vec<Self> = Vec::new();
        for id in row.words.iter().filter_map(|word| word.id.as_ref()) {
            let Some(transcript) = words.get(id).or(live_transcript) else {
                continue;
            };
            match targets
                .iter_mut()
                .find(|target| &target.transcript == transcript)
            {
                Some(target) => target.word_ids.push(id.clone()),
                None => targets.push(Self {
                    transcript: transcript.clone(),
                    key: row.key.clone(),
                    label: row.label.clone(),
                    word_ids: vec![id.clone()],
                }),
            }
        }
        targets
    }

    /// Shipping's `mergeTranscriptSelections`: the selected segments' stored words, one target
    /// per transcript, keyed by the first segment in it.
    pub(super) fn selection(rows: &[&Row], words: &HashMap<String, Arc<str>>) -> Vec<Self> {
        let mut targets: Vec<Self> = Vec::new();
        for row in rows {
            for id in row.words.iter().filter_map(|word| word.id.as_ref()) {
                let Some(transcript) = words.get(id) else {
                    continue;
                };
                match targets
                    .iter_mut()
                    .find(|target| &target.transcript == transcript)
                {
                    Some(target) => target.word_ids.push(id.clone()),
                    None => targets.push(Self {
                        transcript: transcript.clone(),
                        key: row.key.clone(),
                        label: row.label.clone(),
                        word_ids: vec![id.clone()],
                    }),
                }
            }
        }
        targets
    }

    pub(super) fn transcript(&self) -> &Arc<str> {
        &self.transcript
    }

    pub(super) fn word_ids(&self) -> &[String] {
        &self.word_ids
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Person {
    id: String,
    name: String,
    email: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Choice {
    Person(String),
    New(String),
}

#[derive(Clone)]
pub(super) struct SplitTarget {
    pub(super) segment_id: String,
    pub(super) transcript: Arc<str>,
    pub(super) word_ids: Vec<String>,
    pub(super) text: String,
    pub(super) range: Range<usize>,
    pub(super) input: Entity<TextInput>,
    pub(super) expected_source: crate::meeting::store::SplitExpectedSource,
}

pub(super) enum PickerKind {
    /// Opened from a segment's speaker label header.
    Segment {
        segment_id: String,
        targets: Vec<Target>,
    },
    /// Opened from the multi-segment selection bar's "Change speaker".
    Selection { targets: Vec<Target> },
    /// Opened by pressing Enter inside a segment editor in write mode.
    Split(Box<SplitTarget>),
}

pub(super) struct SpeakerPicker {
    id: u64,
    pub(super) kind: PickerKind,
    search: Entity<TextInput>,
    people: Option<(Vec<Person>, Vec<Person>)>,
    pub(super) selected: Option<Choice>,
    pub(super) apply_all: bool,
    assigning: bool,
    _search: Subscription,
}

impl SpeakerPicker {
    pub(super) fn is_segment_header(&self, segment_id: &str) -> bool {
        matches!(
            &self.kind,
            PickerKind::Segment { segment_id: id, .. } if id == segment_id
        )
    }

    pub(super) fn is_selection(&self) -> bool {
        matches!(self.kind, PickerKind::Selection { .. })
    }

    pub(super) fn is_split(&self) -> bool {
        matches!(self.kind, PickerKind::Split(_))
    }

    pub(super) fn is_split_for(&self, segment_id: &str) -> bool {
        matches!(
            &self.kind,
            PickerKind::Split(split) if split.segment_id == segment_id
        )
    }

    pub(super) fn split_segment_id(&self) -> Option<&str> {
        match &self.kind {
            PickerKind::Split(split) => Some(split.segment_id.as_str()),
            _ => None,
        }
    }

    pub(super) fn split_target(&self) -> Option<&SplitTarget> {
        match &self.kind {
            PickerKind::Split(split) => Some(split),
            _ => None,
        }
    }
}

/// Shipping's `buildSpeakerParticipantGroups` and `buildCreateSpeakerParticipantOption`:
/// participants first, then other people, both filtered by name or email; a new name can be
/// added when nobody matches it exactly.
fn groups(
    participants: &[Person],
    contacts: &[Person],
    query: &str,
) -> (Vec<Person>, Vec<Person>, Option<String>) {
    let query = query.trim();
    let lower = query.to_lowercase();
    let matches = |person: &Person| {
        lower.is_empty()
            || person.name.to_lowercase().contains(&lower)
            || person.email.to_lowercase().contains(&lower)
    };
    let keys = |person: &Person| {
        let mut keys = vec![format!("id:{}", person.id)];
        if !person.email.is_empty() {
            keys.push(format!("email:{}", person.email.to_lowercase()));
        }
        keys
    };
    let mut seen = Vec::new();
    let mut listed = Vec::new();
    for person in participants {
        let person_keys = keys(person);
        if person_keys.iter().any(|key| seen.contains(key)) {
            continue;
        }
        seen.extend(person_keys);
        listed.push(person.clone());
    }
    let others: Vec<Person> = contacts
        .iter()
        .filter(|person| keys(person).iter().all(|key| !seen.contains(key)))
        .filter(|person| matches(person))
        .cloned()
        .collect();
    let exists = participants
        .iter()
        .chain(contacts)
        .any(|person| person.name.to_lowercase() == lower || person.email.to_lowercase() == lower);
    let create = (!query.is_empty() && !exists).then(|| query.to_owned());
    (
        listed
            .into_iter()
            .filter(|person| matches(person))
            .collect(),
        others,
        create,
    )
}

fn channel(key: &SegmentKey) -> i32 {
    match key.channel {
        ChannelProfile::DirectMic => 0,
        ChannelProfile::RemoteParty => 1,
        _ => 2,
    }
}

impl TranscriptView {
    pub(super) fn open_picker(
        &mut self,
        segment: String,
        targets: Vec<Target>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !targets.is_empty() {
            self.open_speaker_picker(
                PickerKind::Segment {
                    segment_id: segment,
                    targets,
                },
                window,
                cx,
            );
        }
    }

    /// The selection bar's Change speaker: the chosen person speaks every selected word.
    pub(super) fn open_selection_picker(
        &mut self,
        targets: Vec<Target>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !targets.is_empty() {
            self.open_speaker_picker(PickerKind::Selection { targets }, window, cx);
        }
    }

    /// Write mode's Enter split: opens the speaker picker anchored to the split block.
    pub(super) fn open_split_picker(
        &mut self,
        target: SplitTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !target.word_ids.is_empty() {
            self.open_speaker_picker(PickerKind::Split(Box::new(target)), window, cx);
        }
    }

    /// Dismisses the active speaker picker. When cancelling an unconfirmed write-mode split with
    /// Escape, focus returns to the segment editor without saving; clicking outside commits
    /// pending text. Once a split has been confirmed, its in-flight RPC keeps ownership of the
    /// draft until its reply arrives.
    pub(super) fn dismiss_picker(
        &mut self,
        refocus_split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.picker.take() else {
            return;
        };
        if let PickerKind::Split(split) = picker.kind
            && !self.has_pending_split(&split.segment_id)
        {
            if refocus_split {
                split.input.focus_handle(cx).focus(window, cx);
            } else {
                self.commit(&split.segment_id, cx);
            }
        }
        cx.notify();
    }

    fn open_speaker_picker(
        &mut self,
        kind: PickerKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let previous_split = match self.picker.take() {
            Some(SpeakerPicker {
                kind: PickerKind::Split(split),
                ..
            }) => Some(split.segment_id),
            _ => None,
        };
        let search = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Select or type to add speaker", cx), cx).inline()
        });
        let subscription = cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Changed => {
                if let Some(picker) = &mut this.picker {
                    picker.selected = None;
                }
                cx.notify();
            }
            InputEvent::Submitted => {
                if this
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.selected.is_some())
                {
                    this.confirm_speaker(cx);
                }
            }
            InputEvent::Rejected => {}
        });
        // Set `self.picker` before focusing `search` so blurring the segment editor knows a split
        // preview owns that segment and skips a premature `commit`.
        let apply_all = matches!(kind, PickerKind::Segment { .. });
        self.next_picker_id += 1;
        let picker_id = self.next_picker_id;
        self.picker = Some(SpeakerPicker {
            id: picker_id,
            kind,
            search: search.clone(),
            people: None,
            selected: None,
            apply_all,
            assigning: false,
            _search: subscription,
        });
        search.focus_handle(cx).focus(window, cx);
        if let Some(previous_id) = previous_split
            && !self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.is_split_for(&previous_id))
        {
            self.commit(&previous_id, cx);
        }
        let session = self.session.clone();
        let reply = self.runtime.read(CancellationToken::new(), move |services| async move {
            let people = |rows: Vec<Value>| -> Vec<Person> {
                rows.into_iter()
                    .filter_map(|row| {
                        let name = row["name"].as_str().unwrap_or_default().trim().to_owned();
                        let email = row["email"].as_str().unwrap_or_default().trim().to_owned();
                        (!name.is_empty() || !email.is_empty()).then(|| Person {
                            id: row["id"].as_str().unwrap_or_default().to_owned(),
                            name: if name.is_empty() { email.clone() } else { name },
                            email,
                        })
                    })
                    .collect()
            };
            let participants = services.executor.execute(
                "SELECT p.human_id AS id, COALESCE(NULLIF(h.name, ''), p.display_name) AS name, COALESCE(NULLIF(h.email, ''), p.email) AS email
                 FROM session_participants p LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
                 WHERE p.session_id = ? AND p.deleted_at IS NULL AND p.human_id <> '' AND p.source <> 'excluded'
                 ORDER BY p.created_at, p.id LIMIT 500".into(),
                vec![json!(session)],
            ).await.map_err(failure)?;
            let contacts = services.executor.execute(
                "SELECT id, name, email FROM humans WHERE deleted_at IS NULL ORDER BY name COLLATE NOCASE, id LIMIT 500".into(),
                vec![],
            ).await.map_err(failure)?;
            Ok((people(participants), people(contacts)))
        });
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(people) => {
                        if let Some(picker) = &mut this.picker
                            && picker.id == picker_id
                        {
                            picker.people = Some(people);
                        }
                    }
                    Err(error) => this.error = Some(format!("People unavailable: {error}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn confirm_speaker(&mut self, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        if picker.assigning {
            return;
        }
        let Some(choice) = picker.selected.clone() else {
            return;
        };
        let picker_id = picker.id;
        let (human_id, new_name) = match choice {
            Choice::Person(id) => (id, None),
            Choice::New(name) => (uuid::Uuid::new_v4().to_string(), Some(name)),
        };
        match &picker.kind {
            PickerKind::Split(split) => {
                if self.pending_splits.contains_key(&split.segment_id) {
                    return;
                }
                let split = split.as_ref().clone();
                picker.assigning = true;
                if let Some(editor) = self.editors.get_mut(&split.segment_id) {
                    editor.revision += 1;
                }
                self.pending_splits.insert(
                    split.segment_id.clone(),
                    super::SplitState::Saving {
                        waiters: Vec::new(),
                    },
                );
                let transcript = split.transcript.clone();
                let created_speaker = new_name.is_some();
                let reply = TranscriptStore(self.runtime.clone()).split_speaker(
                    self.session.clone(),
                    SpeakerSplit {
                        transcript_id: split.transcript.clone(),
                        word_ids: split.word_ids.clone(),
                        text: split.text.clone(),
                        range: split.range.clone(),
                        human_id,
                        expected_source: split.expected_source,
                    },
                    new_name,
                );
                let segment_id = split.segment_id;
                cx.spawn(async move |this, cx| {
                    let result = async { reply?.receive().await }.await;
                    if let Ok((_, assigned)) = result
                        && assigned > 0
                    {
                        track_assignment("selection", assigned, created_speaker);
                    }
                    let _ = this.update(cx, |this, cx| {
                        let waiters = match this.pending_splits.remove(&segment_id) {
                            Some(super::SplitState::Saving { waiters }) => waiters,
                            _ => Vec::new(),
                        };
                        match result {
                            Ok((committed_revision, _)) => {
                                if this
                                    .picker
                                    .as_ref()
                                    .is_some_and(|picker| picker.id == picker_id)
                                {
                                    this.picker = None;
                                }
                                this.selected.remove(&segment_id);
                                if this.anchor.as_deref() == Some(segment_id.as_str()) {
                                    this.anchor = None;
                                }
                                if let Some(removed) = this.editors.remove(&segment_id) {
                                    for waiter in removed.save_waiters {
                                        let _ = waiter.send(Ok(()));
                                    }
                                }
                                let refreshed = this
                                    .transcript_revisions
                                    .get(&transcript)
                                    .is_none_or(|&current| current >= committed_revision);
                                if !refreshed {
                                    this.pending_splits.insert(
                                        segment_id.clone(),
                                        super::SplitState::AwaitingRefresh {
                                            transcript,
                                            revision: committed_revision,
                                        },
                                    );
                                }
                                this.sync_editors(cx);
                                for waiter in waiters {
                                    let _ = waiter.send(Ok(()));
                                }
                            }
                            Err(error) => {
                                this.error = Some(format!("Speaker not assigned: {error}"));
                                if matches!(error, desktop_runtime::ServiceError::Conflict) {
                                    if this
                                        .picker
                                        .as_ref()
                                        .is_some_and(|picker| picker.id == picker_id)
                                    {
                                        this.picker = None;
                                    }
                                    this.sync_editors(cx);
                                } else if let Some(picker) = &mut this.picker
                                    && picker.id == picker_id
                                {
                                    picker.assigning = false;
                                }
                                if !this.edit_mode {
                                    this.editors.retain(|id, editor| {
                                        editor.source_conflict.is_some()
                                            || editor.unsaved(cx)
                                            || this.pending_splits.contains_key(id)
                                    });
                                }
                                for waiter in waiters {
                                    let _ = waiter.send(Err(error.clone()));
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
            PickerKind::Segment { targets, .. } | PickerKind::Selection { targets } => {
                let selection = matches!(picker.kind, PickerKind::Selection { .. });
                let Some(first) = targets.first().cloned() else {
                    return;
                };
                // Apply to all reaches the speaker's other segments; the selection bar never does.
                let all = !selection && picker.apply_all;
                let assignments: Vec<SpeakerAssignment> = targets
                    .iter()
                    .filter_map(|target| {
                        Some(SpeakerAssignment {
                            transcript_id: target.transcript.clone(),
                            anchor: target.word_ids.first()?.clone(),
                            human_id: human_id.clone(),
                            scope: match target.key.speaker_index {
                                Some(speaker_index) if all => SpeakerScope::All {
                                    channel: channel(&target.key),
                                    speaker_index,
                                },
                                None if all => SpeakerScope::AllUnnumbered {
                                    key: target.key.clone(),
                                    speaker_label: target.label.to_string(),
                                },
                                _ => SpeakerScope::Segment {
                                    word_ids: target.word_ids.clone(),
                                },
                            },
                        })
                    })
                    .collect();
                if assignments.is_empty() {
                    return;
                }
                picker.assigning = true;
                let scope = if selection {
                    "selection"
                } else if all {
                    "all"
                } else {
                    "segment"
                };
                let word_count: usize = targets.iter().map(|target| target.word_ids.len()).sum();
                let created_speaker = new_name.is_some();
                let reply = TranscriptStore(self.runtime.clone()).assign_participants(
                    self.session.clone(),
                    assignments,
                    all.then(|| first.key.speaker_human_id.clone()).flatten(),
                    new_name,
                );
                cx.spawn(async move |this, cx| {
                    let result = async { reply?.receive().await }.await;
                    if result.is_ok() {
                        track_assignment(scope, word_count, created_speaker);
                    }
                    let _ = this.update(cx, |this, cx| {
                        match result {
                            Ok(()) => {
                                if this
                                    .picker
                                    .as_ref()
                                    .is_some_and(|picker| picker.id == picker_id)
                                {
                                    this.picker = None;
                                }
                                if selection
                                    && this
                                        .picker
                                        .as_ref()
                                        .is_none_or(|picker| !picker.is_selection())
                                {
                                    this.clear_selection();
                                }
                            }
                            Err(error) => {
                                this.error = Some(format!("Speaker not assigned: {error}"));
                                if let Some(picker) = &mut this.picker
                                    && picker.id == picker_id
                                {
                                    picker.assigning = false;
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    /// The picker panel, shown to the right of the segment's speaker label.
    pub(super) fn speaker_picker(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let picker = self.picker.as_ref()?;
        let query = picker.search.read(cx).buffer.text.clone();
        let (participants, others, create) = picker
            .people
            .as_ref()
            .map(|(participants, contacts)| groups(participants, contacts, &query))
            .unwrap_or_default();
        let header = |title: SharedString| {
            div()
                .px_3()
                .pt_2()
                .pb_1()
                .text_size(px(11.))
                .line_height(px(16.5))
                .font_weight(crate::ui::theme::MEDIUM)
                .text_color(colors.muted_foreground)
                .child(title)
        };
        let option = |id: SharedString,
                      choice: Choice,
                      avatar: AnyElement,
                      name: String,
                      email: String,
                      cx: &mut Context<Self>| {
            let selected = picker.selected.as_ref() == Some(&choice);
            div()
                .id(id)
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py(px(6.))
                .text_sm()
                .line_height(px(20.))
                .cursor_pointer()
                .when_else(
                    selected,
                    |row| row.bg(colors.accent).text_color(colors.accent_foreground),
                    move |row| row.hover(move |style| style.bg(colors.accent)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(picker) = &mut this.picker {
                        picker.selected = Some(choice.clone());
                    }
                    cx.notify();
                }))
                .child(avatar)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .truncate()
                                .font_weight(crate::ui::theme::MEDIUM)
                                .child(name),
                        )
                        .when(!email.is_empty(), |view| {
                            view.child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(colors.muted_foreground)
                                    .child(email),
                            )
                        }),
                )
                .into_any_element()
        };
        let participants_heading: SharedString =
            crate::i18n::t("Participants", cx).to_uppercase().into();
        let people_heading: SharedString = crate::i18n::t("People", cx).to_uppercase().into();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (title, people) in [
            (participants_heading, &participants),
            (people_heading.clone(), &others),
        ] {
            if people.is_empty() {
                continue;
            }
            rows.push(header(title).into_any_element());
            for person in people.iter() {
                let name = if self.self_identity.human_id.as_deref() == Some(person.id.as_str()) {
                    crate::meeting::speaker::self_display_label(
                        self.self_identity.name.as_deref(),
                        cx,
                    )
                } else {
                    person.name.clone()
                };
                rows.push(option(
                    format!("speaker-{}", person.id).into(),
                    Choice::Person(person.id.clone()),
                    facehash(&person.name, 28.).into_any_element(),
                    name,
                    person.email.clone(),
                    cx,
                ));
            }
        }
        if let Some(name) = &create {
            if others.is_empty() {
                rows.push(header(people_heading).into_any_element());
            }
            rows.push(option(
                "speaker-new".into(),
                Choice::New(name.clone()),
                div()
                    .size_7()
                    .rounded(radius::FULL)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.muted)
                    .child(
                        svg()
                            .path("editor/PlusIcon.svg")
                            .size(px(14.))
                            .text_color(colors.muted_foreground),
                    )
                    .into_any_element(),
                crate::i18n::tf("Add \"{0}\"", &[("0", name.as_str())], cx),
                String::new(),
                cx,
            ));
        }
        if create.is_none()
            && participants.is_empty()
            && others.is_empty()
            && picker.people.is_some()
        {
            rows.push(
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(colors.muted_foreground)
                    .child(if query.trim().is_empty() {
                        crate::i18n::t("No people", cx)
                    } else {
                        crate::i18n::t("No matching people", cx)
                    })
                    .into_any_element(),
            );
        }
        if query.trim().is_empty() {
            let search = picker.search.focus_handle(cx);
            rows.push(
                div()
                    .id("speaker-create")
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py(px(6.))
                    .text_sm()
                    .line_height(px(20.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.accent))
                    .on_click(move |_, window, cx| search.focus(window, cx))
                    .child(
                        svg()
                            .path("editor/PlusIcon.svg")
                            .size_4()
                            .text_color(colors.foreground),
                    )
                    .child(crate::i18n::t("Create new speaker", cx))
                    .into_any_element(),
            );
        }
        let scope = matches!(picker.kind, PickerKind::Segment { .. });
        let can_confirm = picker.selected.is_some() && !picker.assigning;
        Some(
            div()
                .id("speaker-picker")
                .when(scope, |view| view.ml_2())
                .w(px(320.))
                .occlude()
                .p(px(2.))
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.app_floating_border)
                .bg(colors.app_floating_chrome)
                .shadow_lg()
                .text_color(colors.popover_foreground)
                .font_weight(FontWeight::NORMAL)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                    this.dismiss_picker(false, window, cx);
                }))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape"
                        && this
                            .picker
                            .as_ref()
                            .is_none_or(|picker| picker.search.read(cx).buffer.marked.is_none())
                    {
                        this.dismiss_picker(true, window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .rounded(radius::LG)
                                .border_1()
                                .border_color(colors.app_floating_border)
                                .bg(colors.app_floating_panel)
                                .child(
                                    div().border_b_1().border_color(colors.border).py_1().child(
                                        div()
                                            .h_8()
                                            .px_3()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                svg()
                                                    .path("editor/Search01Icon.svg")
                                                    .size_4()
                                                    .flex_shrink_0()
                                                    .text_color(colors.muted_foreground),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_sm()
                                                    .child(picker.search.clone()),
                                            ),
                                    ),
                                )
                                .child(
                                    div()
                                        .id("speaker-options")
                                        .max_h(px(360.))
                                        .overflow_y_scroll()
                                        .py_1()
                                        .pb_3()
                                        .flex()
                                        .flex_col()
                                        .children(rows),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_3()
                                .py_1()
                                .pl_2()
                                .when(scope, |footer| {
                                    let checked = picker.apply_all;
                                    footer.child(
                                        div()
                                            .id("speaker-apply-all")
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(picker) = &mut this.picker {
                                                    picker.apply_all = !picker.apply_all;
                                                }
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .size_4()
                                                    .rounded(radius::SM)
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .border_1()
                                                    .border_color(if checked {
                                                        colors.primary
                                                    } else {
                                                        colors.input
                                                    })
                                                    .when(checked, |box_| {
                                                        box_.bg(colors.primary).child(
                                                            svg()
                                                                .path("editor/CheckIcon.svg")
                                                                .size(px(12.))
                                                                .text_color(
                                                                    colors.primary_foreground,
                                                                ),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .line_height(px(20.))
                                                    .whitespace_nowrap()
                                                    .text_color(colors.muted_foreground)
                                                    .child(crate::i18n::t("Apply to all", cx)),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id("speaker-confirm")
                                        .h_8()
                                        .px_3()
                                        .rounded(radius::FULL)
                                        .flex()
                                        .items_center()
                                        .bg(colors.primary)
                                        .text_color(colors.primary_foreground)
                                        .text_xs()
                                        .font_weight(crate::ui::theme::MEDIUM)
                                        .when_else(
                                            can_confirm,
                                            |button| {
                                                button
                                                    .cursor_pointer()
                                                    .hover(move |style| {
                                                        style.bg(colors.primary.opacity(0.9))
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_speaker(cx)
                                                    }))
                                            },
                                            |button| button.opacity(0.5),
                                        )
                                        .child(crate::i18n::t("Confirm", cx)),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// 1.x's `participant_assigned` and, when the assignment created the speaker, `contact_created`.
pub(super) fn track_assignment(scope: &'static str, word_count: usize, created_speaker: bool) {
    crate::telemetry::track(
        "participant_assigned",
        &[
            ("assignment_scope", serde_json::json!(scope)),
            ("word_count", serde_json::json!(word_count)),
        ],
    );
    if created_speaker {
        crate::telemetry::track(
            "contact_created",
            &[
                ("entry_point", serde_json::json!("speaker_assignment")),
                ("has_email", serde_json::json!(false)),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(id: &str, name: &str, email: &str) -> Person {
        Person {
            id: id.into(),
            name: name.into(),
            email: email.into(),
        }
    }

    #[test]
    fn participants_lead_people_and_new_names_can_be_added() {
        let participants = [person("a", "Alex Kim", "alex@x.com")];
        let contacts = [
            person("a", "Alex Kim", "alex@x.com"),
            person("b", "Bea Park", "bea@x.com"),
            person("c", "Other Alex", "ALEX@x.com"),
        ];
        let (listed, others, create) = groups(&participants, &contacts, "");
        assert_eq!(listed, [person("a", "Alex Kim", "alex@x.com")]);
        assert_eq!(
            others,
            [person("b", "Bea Park", "bea@x.com")],
            "same email dedupes"
        );
        assert_eq!(create, None);
        let (_, others, create) = groups(&participants, &contacts, "bea");
        assert_eq!(others.len(), 1);
        assert_eq!(create.as_deref(), Some("bea"));
        let (_, _, create) = groups(&participants, &contacts, "Bea Park");
        assert_eq!(create, None, "an existing name is chosen, not added");
    }

    #[test]
    fn unnumbered_same_speaker_lookup_excludes_other_labels_channels_and_transcripts() {
        use anlg_transcript::{RenderedTranscriptSegment, SegmentWord};

        let seg = |id: &str, channel: ChannelProfile, label: &str, word_id: &str| {
            RenderedTranscriptSegment {
                provisional_speaker: None,
                id: id.into(),
                key: SegmentKey {
                    channel,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                speaker_label: label.into(),
                start_ms: 0,
                end_ms: 100,
                text: word_id.into(),
                words: vec![SegmentWord {
                    id: Some(word_id.into()),
                    text: word_id.into(),
                    start_ms: 0,
                    end_ms: 100,
                    channel,
                    is_final: true,
                }],
            }
        };
        let rendered = vec![
            seg("a", ChannelProfile::DirectMic, "Speaker 1", "w1"),
            seg("b", ChannelProfile::DirectMic, "John", "w2"),
            seg("c", ChannelProfile::DirectMic, "Speaker 1", "w3"),
            seg("d", ChannelProfile::RemoteParty, "Speaker 1", "w4"),
            seg("e", ChannelProfile::DirectMic, "Speaker 1", "other-tx-word"),
        ];
        let transcript_words: std::collections::HashSet<&str> =
            ["w1", "w2", "w3", "w4"].into_iter().collect();
        let word_ids = crate::meeting::store::same_speaker_word_ids_in_transcript(
            &rendered,
            &transcript_words,
            "w1",
            &rendered[0].key,
            "Speaker 1",
        );
        assert_eq!(word_ids, vec!["w1", "w3"]);
    }

    fn sql(runtime: &desktop_runtime::RuntimeHandle, sql: &str) -> Vec<Value> {
        let query = sql.to_owned();
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(query, vec![])
                    .await
                    .map_err(failure)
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
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("speaker picker test did not settle");
    }

    #[gpui::test]
    fn unnumbered_apply_to_all_names_every_matching_segment_including_older_live_turns(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::live::{LiveMeeting, LiveState, SessionMode};
        use anlg_listener_core::{LiveTranscriptDelta, LiveTranscriptSegment};
        use anlg_transcript::{FinalizedWord, SegmentWord, WordState};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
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
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        // Baseline words_json has only turn 0; later finalized live turns live in transcript_live_deltas.
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES ('t', 's', 0, 1000, '[{"id":"w0","text":"First","start_ms":0,"end_ms":200,"channel":0}]')"#,
        );
        let store = TranscriptStore(runtime.clone());
        let finalized = |id: &str, text: &str, start_ms: i64, channel: i32| FinalizedWord {
            id: id.into(),
            text: text.into(),
            start_ms,
            end_ms: start_ms + 200,
            channel,
            state: WordState::Final,
            speaker_index: None,
        };
        futures::executor::block_on(
            store
                .journal(
                    "t".into(),
                    "delta-1".into(),
                    LiveTranscriptDelta {
                        new_words: vec![
                            finalized("w1", "Remote", 1000, 1),
                            finalized("w2", "AgedOutMic", 2000, 0),
                            finalized("w3", "RecentRemote", 3000, 1),
                            finalized("w4", "RecentMic", 4000, 0),
                        ],
                        replaced_ids: Vec::new(),
                        partials: Vec::new(),
                    },
                )
                .unwrap()
                .receive(),
        )
        .unwrap();

        let live = cx.update(LiveState::install);
        // Simulate a capped live preview that only carries the newest turns (w3, w4),
        // dropping the older finalized live turn w2.
        let mut meeting =
            LiveMeeting::new(desktop_runtime::SessionId("s".into()), SessionMode::Active);
        meeting.segments = Arc::from([
            Arc::new(LiveTranscriptSegment {
                id: "live-3".into(),
                key: SegmentKey {
                    channel: ChannelProfile::RemoteParty,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: 3000,
                end_ms: 3200,
                text: "RecentRemote".into(),
                words: vec![SegmentWord {
                    id: Some("w3".into()),
                    text: "RecentRemote".into(),
                    start_ms: 3000,
                    end_ms: 3200,
                    channel: ChannelProfile::RemoteParty,
                    is_final: true,
                }],
            }),
            Arc::new(LiveTranscriptSegment {
                id: "live-4".into(),
                key: SegmentKey {
                    channel: ChannelProfile::DirectMic,
                    speaker_index: None,
                    speaker_human_id: None,
                },
                start_ms: 4000,
                end_ms: 4200,
                text: "RecentMic".into(),
                words: vec![SegmentWord {
                    id: Some("w4".into()),
                    text: "RecentMic".into(),
                    start_ms: 4000,
                    end_ms: 4200,
                    channel: ChannelProfile::DirectMic,
                    is_final: true,
                }],
            }),
        ]);
        live.update(cx, |state, cx| state.set(Some(meeting), cx));

        let runtime_view = runtime.clone();
        let (view, cx) = cx.add_window_view(|_, cx| {
            TranscriptView::new(runtime_view, desktop_runtime::SessionId("s".into()), cx)
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| !view.segments.is_empty())
        });

        // Click the recent unnumbered live segment (w4) and confirm with Apply to all (default true).
        let (segment_id, targets) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let live_row = rows
                .iter()
                .find(|row| {
                    row.words
                        .iter()
                        .any(|word| word.id.as_deref() == Some("w4"))
                })
                .expect("live row w4 should be rendered");
            let targets = Target::for_row(
                live_row,
                &view.word_transcripts,
                view.latest_transcript.as_ref(),
            );
            assert!(
                !targets.is_empty(),
                "live unnumbered segment should resolve a target"
            );
            (live_row.id.clone(), targets)
        });
        view.update_in(cx, |view, window, cx| {
            view.open_picker(segment_id, targets, window, cx);
            let picker = view.picker.as_mut().unwrap();
            assert!(picker.apply_all);
            picker.selected = Some(Choice::Person("alice".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none()
                    && view.segments.iter().any(|seg| {
                        seg.words.iter().any(|w| w.id.as_deref() == Some("w4"))
                            && seg.speaker_label == "Alice"
                    })
            })
        });

        // While capture is still active, merged rows must immediately reflect Alice on
        // baseline w0, aged-out live turn w2, and the still-live turn w4.
        view.read_with(cx, |view, cx| {
            let live_rows = view.rows(cx);
            let live_label_for = |word_id: &str| {
                live_rows
                    .iter()
                    .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                    .map(|row| (row.label.to_string(), row.key.speaker_human_id.clone()))
                    .unwrap()
            };
            assert_eq!(live_label_for("w0"), ("Alice".into(), Some("alice".into())));
            assert_eq!(live_label_for("w2"), ("Alice".into(), Some("alice".into())));
            assert_eq!(
                live_label_for("w4"),
                ("Alice".into(), Some("alice".into())),
                "live segment should show the assigned speaker immediately during capture"
            );
            assert_ne!(live_label_for("w1").0, "Alice");
            assert_ne!(live_label_for("w3").0, "Alice");
        });

        // Stop recording and verify all DirectMic turns — baseline w0, aged-out live turn w2,
        // and recent live turn w4 — are named Alice while RemoteParty turns stay unnamed.
        live.update(cx, |state, cx| state.set(None, cx));
        let loaded = futures::executor::block_on(
            store
                .load(
                    desktop_runtime::SessionId("s".into()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let label_for = |word_id: &str| {
            loaded
                .segments
                .iter()
                .find(|segment| {
                    segment
                        .words
                        .iter()
                        .any(|w| w.id.as_deref() == Some(word_id))
                })
                .map(|segment| segment.speaker_label.clone())
                .unwrap()
        };
        assert_eq!(label_for("w0"), "Alice");
        assert_eq!(
            label_for("w2"),
            "Alice",
            "older live turn outside preview must be named"
        );
        assert_eq!(label_for("w4"), "Alice");
        assert_ne!(label_for("w1"), "Alice");
        assert_ne!(label_for("w3"), "Alice");

        // Reassigning just segment w4 with Apply to all unchecked keeps w0 and w2 as Alice.
        let (single_segment, single_targets) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let row = rows
                .iter()
                .find(|row| {
                    row.words
                        .iter()
                        .any(|word| word.id.as_deref() == Some("w4"))
                })
                .unwrap();
            (
                row.id.clone(),
                Target::for_row(row, &view.word_transcripts, None),
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.open_picker(single_segment, single_targets, window, cx);
            let picker = view.picker.as_mut().unwrap();
            picker.apply_all = false;
            picker.selected = Some(Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.picker.is_none())
        });

        let reloaded = futures::executor::block_on(
            store
                .load(
                    desktop_runtime::SessionId("s".into()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let reloaded_label = |word_id: &str| {
            reloaded
                .segments
                .iter()
                .find(|segment| {
                    segment
                        .words
                        .iter()
                        .any(|w| w.id.as_deref() == Some(word_id))
                })
                .map(|segment| segment.speaker_label.clone())
                .unwrap()
        };
        assert_eq!(reloaded_label("w0"), "Alice");
        assert_eq!(reloaded_label("w2"), "Alice");
        assert_eq!(reloaded_label("w4"), "Bob");

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn resumed_recording_speaker_assignment_persists_across_transcript_boundary(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::meeting::live::{LiveMeeting, LiveState, SessionMode};
        use anlg_listener_core::{LiveTranscriptDelta, LiveTranscriptSegment};
        use anlg_transcript::{FinalizedWord, SegmentWord, WordState};

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        sql(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Resumed Sync')",
        );
        sql(
            &runtime,
            "INSERT INTO humans (id, name) VALUES ('alice', 'Alice'), ('bob', 'Bob')",
        );
        sql(
            &runtime,
            r#"INSERT INTO transcripts (id, session_id, started_at_ms, ended_at_ms, words_json)
            VALUES
              ('t1', 's', 0, 1000, '[{"id":"w_remote","text":"Other","start_ms":0,"end_ms":200,"channel":1},{"id":"w1","text":"Before","start_ms":300,"end_ms":500,"channel":0}]'),
              ('t2', 's', 5000, NULL, '[]')"#,
        );
        let store = TranscriptStore(runtime.clone());
        futures::executor::block_on(
            store
                .journal(
                    "t2".into(),
                    "delta-resume".into(),
                    LiveTranscriptDelta {
                        new_words: vec![FinalizedWord {
                            id: "w2".into(),
                            text: "Resumed".into(),
                            start_ms: 600,
                            end_ms: 800,
                            channel: 0,
                            state: WordState::Final,
                            speaker_index: None,
                        }],
                        replaced_ids: Vec::new(),
                        partials: Vec::new(),
                    },
                )
                .unwrap()
                .receive(),
        )
        .unwrap();

        let live = cx.update(LiveState::install);
        let mut meeting =
            LiveMeeting::new(desktop_runtime::SessionId("s".into()), SessionMode::Active);
        meeting.segments = Arc::from([Arc::new(LiveTranscriptSegment {
            id: "live-resumed".into(),
            key: SegmentKey {
                channel: ChannelProfile::DirectMic,
                speaker_index: None,
                speaker_human_id: None,
            },
            start_ms: 5600,
            end_ms: 5800,
            text: "Resumed".into(),
            words: vec![SegmentWord {
                id: Some("w2".into()),
                text: "Resumed".into(),
                start_ms: 5600,
                end_ms: 5800,
                channel: ChannelProfile::DirectMic,
                is_final: true,
            }],
        })]);
        live.update(cx, |state, cx| state.set(Some(meeting), cx));

        let runtime_view = runtime.clone();
        let (view, cx) = cx.add_window_view(|_, cx| {
            TranscriptView::new(runtime_view, desktop_runtime::SessionId("s".into()), cx)
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                !view.segments.is_empty() && view.latest_transcript.as_deref() == Some("t2")
            })
        });

        // Verify a multi-transcript row splits cleanly into one Target per transcript without
        // dropping resumed words, and that live merge preserves transcript boundaries.
        let (first_segment, first_targets) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let row1 = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("w1")))
                .expect("original turn w1 should render");
            let row2 = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("w2")))
                .expect("resumed turn w2 should render");
            assert_ne!(
                row1.id, row2.id,
                "resumed live row must keep its own transcript boundary"
            );

            let combined = Row {
                id: "combined".into(),
                transcript: None,
                key: row1.key.clone(),
                label: row1.label.clone(),
                is_self: false,
                start_ms: 0,
                words: [row1.words[0].clone(), row2.words[0].clone()].into(),
                text: "Before Resumed".into(),
            };
            let split_targets = Target::for_row(
                &combined,
                &view.word_transcripts,
                view.latest_transcript.as_ref(),
            );
            assert_eq!(split_targets.len(), 2);
            assert_eq!(split_targets[0].transcript().as_ref(), "t1");
            assert_eq!(split_targets[0].word_ids(), &["w1"]);
            assert_eq!(split_targets[1].transcript().as_ref(), "t2");
            assert_eq!(split_targets[1].word_ids(), &["w2"]);

            (
                row1.id.clone(),
                Target::for_row(
                    row1,
                    &view.word_transcripts,
                    view.latest_transcript.as_ref(),
                ),
            )
        });

        // Name the original unnumbered turn with Apply to all; both t1 (w1) and resumed t2 (w2)
        // must be assigned to Alice immediately and in SQLite.
        view.update_in(cx, |view, window, cx| {
            view.open_picker(first_segment, first_targets, window, cx);
            let picker = view.picker.as_mut().unwrap();
            assert!(picker.apply_all);
            picker.selected = Some(Choice::Person("alice".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| {
                view.picker.is_none()
                    && view.segments.iter().any(|seg| {
                        seg.words.iter().any(|w| w.id.as_deref() == Some("w2"))
                            && seg.speaker_label == "Alice"
                    })
            })
        });

        view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let label = |word_id: &str| {
                rows.iter()
                    .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                    .map(|row| row.label.to_string())
                    .unwrap()
            };
            assert_eq!(label("w1"), "Alice");
            assert_eq!(label("w2"), "Alice");
            assert_ne!(label("w_remote"), "Alice");
        });

        // Narrowing just the resumed segment (w2) to Bob keeps w1 as Alice.
        let (resumed_segment, resumed_targets) = view.read_with(cx, |view, cx| {
            let rows = view.rows(cx);
            let row2 = rows
                .iter()
                .find(|row| row.words.iter().any(|w| w.id.as_deref() == Some("w2")))
                .unwrap();
            (
                row2.id.clone(),
                Target::for_row(
                    row2,
                    &view.word_transcripts,
                    view.latest_transcript.as_ref(),
                ),
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.open_picker(resumed_segment, resumed_targets, window, cx);
            let picker = view.picker.as_mut().unwrap();
            picker.apply_all = false;
            picker.selected = Some(Choice::Person("bob".into()));
            view.confirm_speaker(cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |view, _| view.picker.is_none())
        });

        let loaded = futures::executor::block_on(
            store
                .load(
                    desktop_runtime::SessionId("s".into()),
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        let persisted_label = |word_id: &str| {
            loaded
                .segments
                .iter()
                .find(|seg| seg.words.iter().any(|w| w.id.as_deref() == Some(word_id)))
                .map(|seg| seg.speaker_label.clone())
                .unwrap()
        };
        assert_eq!(persisted_label("w1"), "Alice");
        assert_eq!(persisted_label("w2"), "Bob");
        assert_ne!(persisted_label("w_remote"), "Alice");
        assert_ne!(persisted_label("w_remote"), "Bob");

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
