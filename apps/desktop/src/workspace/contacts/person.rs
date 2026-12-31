use std::sync::{Arc, Mutex};

use gpui::{
    AnyElement, Context, Entity, EntityId, Focusable, KeyDownEvent, MouseButton, Pixels,
    SharedString, Subscription, Window, div, prelude::*, px, svg,
};

use super::{
    Contacts, ContactsEvent, Dismissal, Page, avatar,
    data::{Channel, Human, RelatedNote, label_name, note_date, visible_notes},
    dropdown, focus_input, icon_button, menu_trigger,
    ops::{Entries, EntryRows, Field, Kind, Write, same_value},
    radio_item, red, related_note_label, text_sm, text_xs,
};
use crate::product::controls;
use crate::ui::a11y::Accessible;
use crate::ui::{
    components::{BUTTON_HEIGHT, Button, ButtonVariant, floating},
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
    wrapped_text::wrapped_text,
};
use crate::workspace::resource_list::step_menu;

const FIELDS: [(Field, &str, &str); 6] = [
    (Field::Name, "Name", "Name"),
    (Field::JobTitle, "Job Title", "Software Engineer"),
    (Field::Email, "Email", "john@example.com"),
    (Field::Phone, "Phone", "+1 (555) 123-4567"),
    (
        Field::LinkedIn,
        "LinkedIn",
        "https://www.linkedin.com/in/johntopia/",
    ),
    (Field::Memo, "Notes", "Add notes about this contact..."),
];

const FIELD_MIN_WIDTH: Pixels = px(140.);
const LABEL_WIDTH: Pixels = px(112.);
const PICKER_PADDING: Pixels = px(12.);
const SUMMARY_PLACEHOLDER: &str = "AI-generated summary of all interactions and notes with this contact will appear here. This will synthesize key discussion points, action items, and relationship context across all meetings and notes.";

struct EntryRow {
    committed: SharedString,
    refused: Option<SharedString>,
    label: Option<SharedString>,
    saving: usize,
    input: Entity<TextInput>,
    _subscriptions: [Subscription; 2],
}

struct EntryList {
    channel: Channel,
    label: Option<SharedString>,
    rows: Vec<EntryRow>,
    record: Arc<Mutex<EntryRows>>,
    draft: Option<EntryRow>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelTarget {
    Primary,
    Row(EntityId),
}

struct LabelMenu {
    channel: Channel,
    primary: SharedString,
    target: LabelTarget,
    highlighted: usize,
}

struct OrganizationPicker {
    search: Entity<TextInput>,
    highlighted: Option<usize>,
    _subscription: Subscription,
}

pub(super) struct PersonPage {
    pub id: SharedString,
    fields: Vec<(Field, Entity<TextInput>)>,
    synced: Human,
    entries: [EntryList; 2],
    label_menu: Option<LabelMenu>,
    email_typed: bool,
    pub notes: Option<Vec<RelatedNote>>,
    notes_search: Entity<TextInput>,
    notes_newest: bool,
    pub notes_menu: bool,
    notes_dismissal: Dismissal,
    picker: Option<OrganizationPicker>,
    picker_dismissal: Dismissal,
    _subscriptions: Vec<Subscription>,
}

fn field_placeholder(field: Field, fallback: &'static str, cx: &gpui::App) -> &'static str {
    match field {
        Field::Name | Field::JobTitle | Field::Memo => crate::i18n::t(fallback, cx),
        _ => fallback,
    }
}

impl PersonPage {
    pub fn new(human: &Human, window: &mut Window, cx: &mut Context<Contacts>) -> Self {
        let mut subscriptions = Vec::new();
        let fields: Vec<(Field, Entity<TextInput>)> = FIELDS
            .iter()
            .map(|&(field, label, placeholder)| {
                let value = stored(human, field);
                let input = cx.new(|cx| {
                    let mut input = TextInput::new(field_placeholder(field, placeholder, cx), cx)
                        .inline()
                        .label(crate::i18n::t(label, cx));
                    if field == Field::Memo {
                        input = input.multiline().fill();
                    }
                    input.set_text(value.to_string(), cx);
                    input
                });
                input.focus_handle(cx).tab_stop(true);
                let id = human.id.clone();
                subscriptions.push(cx.subscribe(&input, move |this, input, event, cx| {
                    if matches!(event, InputEvent::Changed) {
                        let value = input.read(cx).buffer.text.clone();
                        let id = id.to_string();
                        let write = match field {
                            Field::Email => {
                                if let Some(page) = this.person_page() {
                                    page.email_typed = true;
                                }
                                Write::TypeEmail { id, value }
                            }
                            _ => Write::UpdateHuman { id, field, value },
                        };
                        this.write(write, cx);
                    }
                }));
                if field == Field::Email {
                    subscriptions.push(cx.on_focus_out(
                        &input.focus_handle(cx),
                        window,
                        |this, _, window, cx| this.finish_left_email(window, cx),
                    ));
                }
                (field, input)
            })
            .collect();
        let notes_search =
            cx.new(|cx| TextInput::new(crate::i18n::t("Search...", cx), cx).inline());
        subscriptions.push(cx.observe(&notes_search, |_, _, cx| cx.notify()));
        let locale_fields: Vec<(Field, &'static str, Entity<TextInput>)> = fields
            .iter()
            .zip(FIELDS.iter())
            .map(|((field, input), &(_, _, placeholder))| (*field, placeholder, input.clone()))
            .collect();
        let locale_notes_search = notes_search.clone();
        subscriptions.push(cx.observe_global::<crate::i18n::LocaleState>(move |_, cx| {
            for &(field, placeholder, ref input) in &locale_fields {
                let localized = field_placeholder(field, placeholder, cx);
                input.update(cx, |input, cx| {
                    input.set_placeholder(localized);
                    cx.notify();
                });
            }
            let search_placeholder = crate::i18n::t("Search...", cx);
            locale_notes_search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder);
                cx.notify();
            });
            cx.notify();
        }));
        let mut page = Self {
            id: human.id.clone(),
            fields,
            synced: human.clone(),
            entries: Channel::ALL.map(EntryList::new),
            label_menu: None,
            email_typed: false,
            notes: None,
            notes_search,
            notes_newest: true,
            notes_menu: false,
            notes_dismissal: Dismissal::default(),
            picker: None,
            picker_dismissal: Dismissal::default(),
            _subscriptions: subscriptions,
        };
        page.sync_entries(human, window, cx);
        page
    }

    pub fn sync_fields(&mut self, human: &Human, window: &Window, cx: &mut Context<Contacts>) {
        for (field, input) in &self.fields {
            let (next, previous) = (stored(human, *field), stored(&self.synced, *field));
            if next != previous
                && !input.focus_handle(cx).is_focused(window)
                && input.read(cx).buffer.text.as_str() == previous.as_ref()
            {
                input.update(cx, |input, cx| input.set_text(next.to_string(), cx));
            }
        }
        self.synced = human.clone();
    }

    pub fn sync_entries(&mut self, human: &Human, window: &mut Window, cx: &mut Context<Contacts>) {
        for list in &mut self.entries {
            list.sync(human, window, cx);
        }
    }

    fn list(&self, channel: Channel) -> &EntryList {
        &self.entries[channel as usize]
    }

    fn list_with(&mut self, input: EntityId) -> Option<&mut EntryList> {
        self.entries.iter_mut().find(|list| {
            list.rows
                .iter()
                .chain(&list.draft)
                .any(|row| row.input.entity_id() == input)
        })
    }
}

impl EntryList {
    fn new(channel: Channel) -> Self {
        Self {
            channel,
            label: None,
            rows: Vec::new(),
            record: Arc::default(),
            draft: None,
        }
    }

    fn sync(&mut self, human: &Human, window: &mut Window, cx: &mut Context<Contacts>) {
        let record = self.record.clone();
        let mut record = record.lock().unwrap();
        for row in &mut self.rows {
            if record.dropped_here(row.input.entity_id().as_u64())
                && row.input.read(cx).buffer.text.trim() != row.committed.as_ref()
            {
                row.committed = SharedString::default();
            }
        }
        self.match_rows(human.additional(self.channel), window, cx);
        let labels = human.labels(self.channel);
        let label = |label: &str| SharedString::new(label);
        self.label = labels.primary(human.primary(self.channel)).map(label);
        for row in self.rows.iter_mut().filter(|row| !row.committed.is_empty()) {
            row.label = labels.additional(&row.committed).map(label);
        }
        record.refresh(
            self.rows
                .iter()
                .map(|row| (row.input.entity_id().as_u64(), row.committed.to_string())),
        );
    }

    fn match_rows(
        &mut self,
        stored: &[SharedString],
        window: &mut Window,
        cx: &mut Context<Contacts>,
    ) {
        if self
            .rows
            .iter()
            .map(|row| &row.committed)
            .filter(|value| !value.is_empty())
            .eq(stored)
        {
            return;
        }
        let mut previous = std::mem::take(&mut self.rows);
        self.rows = stored
            .iter()
            .map(
                |value| match previous.iter().position(|row| &row.committed == value) {
                    Some(index) => previous.remove(index),
                    None => entry_row(self.channel, value.clone(), window, cx),
                },
            )
            .collect();
        self.rows
            .extend(previous.into_iter().filter(|row| row.committed.is_empty()));
    }

    fn save(&self, contact: &SharedString, row: &mut EntryRow, value: String) -> Write {
        row.committed = value.clone().into();
        row.refused = None;
        row.saving += 1;
        Write::Entry {
            id: contact.to_string(),
            channel: self.channel,
            row: row.input.entity_id().as_u64(),
            value,
            label: row.label.as_ref().map(ToString::to_string),
            wanted: self
                .rows
                .iter()
                .map(|row| {
                    (
                        row.committed.to_string(),
                        row.label.as_ref().map(ToString::to_string),
                    )
                })
                .collect(),
            rows: self.record.clone(),
        }
    }
}

fn stored(human: &Human, field: Field) -> &SharedString {
    match field {
        Field::Name => &human.name,
        Field::JobTitle => &human.job_title,
        Field::Email => &human.email,
        Field::Phone => &human.phone,
        Field::LinkedIn => &human.linkedin,
        Field::Memo => &human.memo,
        Field::Organization => &human.organization_id,
    }
}

fn entry_row(
    channel: Channel,
    value: SharedString,
    window: &mut Window,
    cx: &mut Context<Contacts>,
) -> EntryRow {
    let input = cx.new(|cx| {
        let placeholder = match channel {
            Channel::Email => "jane@example.com",
            Channel::Phone => "+1 (555) 123-4567",
        };
        let mut input = TextInput::new(placeholder, cx)
            .inline()
            .label(channel.name(cx).text);
        input.set_text(value.to_string(), cx);
        input
    });
    let entity = input.entity_id();
    let handle = input.focus_handle(cx).tab_stop(true);
    let blur = cx.on_focus_out(&handle, window, move |this, _, window, cx| {
        if !this.typing_a_duplicate(entity, window, cx) {
            this.commit_entry(entity, cx)
        }
    });
    let submit = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
        if matches!(event, InputEvent::Submitted) {
            let entity = input.entity_id();
            if let Some(page) = this.person_page()
                && let Some(list) = page.list_with(entity)
                && let Some(row) = list.rows.iter_mut().find(|row| row.input == *input)
            {
                row.refused = None;
            }
            this.focus.focus(window, cx);
        }
    });
    EntryRow {
        committed: value,
        refused: None,
        label: None,
        saving: 0,
        input,
        _subscriptions: [blur, submit],
    }
}

impl Contacts {
    fn person_page(&mut self) -> Option<&mut PersonPage> {
        match &mut self.page {
            Page::Person(page) => Some(page),
            _ => None,
        }
    }

    pub(super) fn finish_left_email(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.person_page().is_some_and(|page| {
            page.fields.iter().any(|(field, input)| {
                *field == Field::Email && input.focus_handle(cx).is_focused(window)
            })
        }) {
            return;
        }
        self.finish_email(cx);
    }

    pub(crate) fn finish_edits(&mut self, cx: &mut Context<Self>) {
        self.finish_email(cx);
        let Some(page) = self.person_page() else {
            return;
        };
        let inputs = page
            .entries
            .iter()
            .flat_map(|list| list.rows.iter().chain(&list.draft))
            .map(|row| row.input.entity_id())
            .collect::<Vec<_>>();
        for input in inputs {
            self.commit_entry(input, cx);
        }
    }

    fn typing_a_duplicate(&mut self, input: EntityId, window: &Window, cx: &Context<Self>) -> bool {
        let Some(page) = self.person_page() else {
            return false;
        };
        let primary = |channel: Channel| {
            page.fields
                .iter()
                .find(|(field, _)| *field == channel.field())
                .map(|(_, input)| input.read(cx).buffer.text.as_str())
        };
        page.entries.iter().any(|list| {
            let row = list
                .rows
                .iter()
                .chain(&list.draft)
                .find(|row| row.input.entity_id() == input);
            row.is_some_and(|row| {
                let typed = row.input.read(cx).buffer.text.as_str();
                !typed.trim().is_empty()
                    && row.input.focus_handle(cx).is_focused(window)
                    && list
                        .rows
                        .iter()
                        .filter(|other| other.input != row.input)
                        .map(|other| other.committed.as_ref())
                        .chain(primary(list.channel))
                        .any(|other| same_value(other, typed))
            })
        })
    }

    fn finish_email(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        if !std::mem::take(&mut page.email_typed) {
            return;
        }
        let id = page.id.to_string();
        let Some((_, input)) = page.fields.iter().find(|(field, _)| *field == Field::Email) else {
            return;
        };
        let value = input.read(cx).buffer.text.clone();
        let rows = page.list(Channel::Email).record.clone();
        self.write(Write::FinishEmail { id, value, rows }, cx);
    }

    fn commit_entry(&mut self, input: EntityId, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        let contact = page.id.clone();
        let Some(list) = page.list_with(input) else {
            return;
        };
        if let Some(mut row) = list.draft.take_if(|row| row.input.entity_id() == input) {
            let value = row.input.read(cx).buffer.text.trim().to_owned();
            if !value.is_empty() {
                row.input
                    .update(cx, |input, cx| input.set_text(value.clone(), cx));
                let write = list.save(&contact, &mut row, value);
                list.rows.push(row);
                self.write(write, cx);
            }
            cx.notify();
            return;
        }
        let Some(index) = list
            .rows
            .iter()
            .position(|row| row.input.entity_id() == input)
        else {
            return;
        };
        let row = &list.rows[index];
        let value = row.input.read(cx).buffer.text.trim().to_owned();
        if row
            .refused
            .as_ref()
            .is_some_and(|refused| *refused == value)
        {
            return;
        }
        if row.committed == value {
            if value.is_empty() {
                list.rows.remove(index);
                cx.notify();
            }
            return;
        }
        let mut row = list.rows.remove(index);
        let write = list.save(&contact, &mut row, value.clone());
        if !value.is_empty() {
            row.input.update(cx, |input, cx| input.set_text(value, cx));
            list.rows.insert(index, row);
        }
        self.write(write, cx);
        cx.notify();
    }

    fn remove_entry(&mut self, input: EntityId, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        let contact = page.id.clone();
        let Some(list) = page.list_with(input) else {
            return;
        };
        let Some(index) = list
            .rows
            .iter()
            .position(|row| row.input.entity_id() == input)
        else {
            return;
        };
        let mut row = list.rows.remove(index);
        let write = list.save(&contact, &mut row, String::new());
        self.write(write, cx);
        cx.notify();
    }

    pub(super) fn entry_answered(
        &mut self,
        id: &str,
        channel: Channel,
        row: Option<u64>,
        rows: &Mutex<EntryRows>,
        refused: bool,
    ) {
        let mut rows = rows.lock().unwrap();
        if let Some(human) = Arc::make_mut(&mut self.data)
            .humans
            .iter_mut()
            .find(|human| human.id == id)
        {
            let entries = rows.show_saved(Entries {
                primary: human.primary(channel).to_string(),
                additional: human
                    .additional(channel)
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                labels: human.labels(channel).clone(),
            });
            human.set_additional(
                channel,
                entries.additional.into_iter().map(Into::into).collect(),
                entries.labels,
            );
        }
        if let Some(row) = row
            && let Some(page) = self.person_page()
            && let Some(list) = page.list_with(row.into())
            && let Some(entry) = list
                .rows
                .iter_mut()
                .find(|entry| entry.input.entity_id().as_u64() == row)
        {
            entry.saving -= 1;
            if refused && entry.saving == 0 {
                entry.refused = Some(std::mem::take(&mut entry.committed));
                rows.forget(row);
            }
        }
    }

    fn add_entry(&mut self, channel: Channel, window: &mut Window, cx: &mut Context<Self>) {
        let row = entry_row(channel, SharedString::default(), window, cx);
        focus_input(&row.input, window, cx);
        if let Some(page) = self.person_page() {
            page.entries[channel as usize].draft = Some(row);
        }
        cx.notify();
    }

    fn open_labels(
        &mut self,
        channel: Channel,
        target: LabelTarget,
        label: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let highlighted = channel
            .labels()
            .iter()
            .position(|known| Some(*known) == label)
            .map_or(0, |index| index + 1);
        if let Some(page) = self.person_page() {
            let primary = page
                .fields
                .iter()
                .find(|(field, _)| *field == channel.field())
                .map(|(_, input)| input.read(cx).buffer.text.clone().into())
                .unwrap_or_default();
            page.label_menu = Some(LabelMenu {
                channel,
                primary,
                target,
                highlighted,
            });
        }
        cx.notify();
    }

    fn close_labels(&mut self) {
        if let Some(page) = self.person_page() {
            page.label_menu = None;
        }
    }

    fn choose_label(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        let Some(menu) = page.label_menu.take() else {
            return;
        };
        cx.notify();
        let id = page.id.to_string();
        let list = &mut page.entries[menu.channel as usize];
        let (shown, row) = match menu.target {
            LabelTarget::Primary => (&mut list.label, None),
            LabelTarget::Row(input) => {
                let Some(row) = list
                    .rows
                    .iter_mut()
                    .find(|row| row.input.entity_id() == input && !row.committed.is_empty())
                else {
                    return;
                };
                (&mut row.label, Some(input.as_u64()))
            }
        };
        let label = index
            .checked_sub(1)
            .and_then(|index| menu.channel.labels().get(index))
            .copied();
        if shown.as_deref() == label {
            return;
        }
        *shown = label.map(Into::into);
        let write = Write::EntryLabel {
            id,
            channel: menu.channel,
            primary: menu.primary.to_string(),
            row,
            label: label.map(str::to_owned),
            rows: list.record.clone(),
        };
        self.write(write, cx);
    }

    fn label_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(menu) = self.person_page().and_then(|page| page.label_menu.as_mut()) else {
            return;
        };
        let options = (0..=menu.channel.labels().len()).collect::<Vec<_>>();
        match event.keystroke.key.as_str() {
            "tab" => self.close_labels(),
            _ if event.keystroke.modifiers.modified() => return,
            key @ ("up" | "down") => {
                menu.highlighted =
                    step_menu(Some(menu.highlighted), &options, key == "down").unwrap_or_default();
            }
            "enter" | "space" if event.is_held => {}
            "enter" | "space" => {
                let highlighted = menu.highlighted;
                self.choose_label(highlighted, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn set_organization(&mut self, organization: String, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        page.picker = None;
        let id = page.id.to_string();
        self.write(
            Write::UpdateHuman {
                id,
                field: Field::Organization,
                value: organization,
            },
            cx,
        );
        cx.notify();
    }

    fn create_organization(&mut self, name: String, cx: &mut Context<Self>) {
        let organization = uuid::Uuid::new_v4().to_string();
        self.write(
            Write::CreateOrganization {
                id: organization.clone(),
                owner: super::data::LOCAL_OWNER.into(),
                name,
            },
            cx,
        );
        self.set_organization(organization, cx);
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Search or add company", cx), cx)
                .inline()
                .label(crate::i18n::t("Company", cx))
        });
        let subscription = cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Changed => {
                if let Some(picker) = this.person_page().and_then(|page| page.picker.as_mut()) {
                    picker.highlighted = None;
                }
                cx.notify();
            }
            InputEvent::Submitted => this.choose_highlighted(cx),
            InputEvent::Rejected => {}
        });
        focus_input(&search, window, cx);
        if let Some(page) = self.person_page() {
            page.picker = Some(OrganizationPicker {
                search,
                highlighted: None,
                _subscription: subscription,
            });
        }
        cx.notify();
    }

    fn picker_options(
        &self,
        cx: &gpui::App,
    ) -> (Vec<(SharedString, SharedString)>, Option<String>) {
        let Page::Person(page) = &self.page else {
            return (Vec::new(), None);
        };
        let Some(picker) = &page.picker else {
            return (Vec::new(), None);
        };
        let term = picker.search.read(cx).buffer.text.clone();
        let query = term.to_lowercase();
        let matches = self
            .data
            .organizations
            .iter()
            .filter(|organization| {
                term.trim().is_empty() || organization.name.to_lowercase().contains(&query)
            })
            .map(|organization| (organization.id.clone(), organization.name.clone()))
            .collect::<Vec<_>>();
        let create =
            (!term.trim().is_empty() && matches.is_empty()).then(|| term.trim().to_owned());
        (matches, create)
    }

    fn choose_highlighted(&mut self, cx: &mut Context<Self>) {
        let (matches, create) = self.picker_options(cx);
        let highlighted = self
            .person_page()
            .and_then(|page| page.picker.as_ref())
            .and_then(|picker| picker.highlighted);
        match highlighted {
            Some(index) if index < matches.len() => {
                self.set_organization(matches[index].0.to_string(), cx)
            }
            _ => {
                if let Some(name) = create {
                    self.create_organization(name, cx);
                }
            }
        }
    }

    fn move_highlight(&mut self, down: bool, cx: &mut Context<Self>) {
        let (matches, create) = self.picker_options(cx);
        let count = matches.len() + usize::from(create.is_some());
        if let Some(picker) = self.person_page().and_then(|page| page.picker.as_mut())
            && count > 0
        {
            picker.highlighted = Some(match (picker.highlighted, down) {
                (Some(index), true) if index + 1 < count => index + 1,
                (_, true) => 0,
                (Some(index), false) if index > 0 && index < count => index - 1,
                (_, false) => count - 1,
            });
            cx.notify();
        }
    }

    pub(super) fn person(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = theme(window);
        let Page::Person(page) = &self.page else {
            return div().into_any_element();
        };
        let human = self.data.human(&page.id).cloned().unwrap_or_default();
        let owner = self.owner();
        let own_card = human.id == owner;
        let name = human.avatar_name();
        let compact = avatar::person(human.avatar.as_ref(), &name, 24.);
        let large = avatar::person(human.avatar.as_ref(), &name, 64.);
        let duplicates = if own_card {
            Vec::new()
        } else {
            self.data
                .duplicates(&human, &owner)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        };
        let notes = page.notes.clone().unwrap_or_default();
        let is_self = !human.id.is_empty() && self.data.is_self(&human.id, &owner);
        let self_badge = is_self.then(|| {
            let you = crate::i18n::t_resolved("You", cx);
            div()
                .id("contact-self-badge")
                .debug_selector(|| "contact-self-badge".into())
                .flex_shrink_0()
                .px_2()
                .py(px(2.))
                .rounded(radius::FULL)
                .bg(colors.secondary)
                .text_color(colors.secondary_foreground)
                .text_size(px(11.))
                .line_height(px(16.))
                .font_weight(crate::ui::theme::MEDIUM)
                .child(you.text)
                .into_any_element()
        });
        let actions = (!human.id.is_empty()).then(|| {
            let self_toggle = self
                .self_toggle(&human, is_self, colors, cx)
                .into_any_element();
            let enrich = (!own_card).then(|| self.enrich(&human, colors, cx).into_any_element());
            div()
                .mb_2()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(self_toggle)
                .children(enrich)
                .into_any_element()
        });
        let header = self.header(
            human.localized_display_name(cx),
            self_badge,
            compact,
            false,
            human.pinned,
            human.avatar.is_some(),
            actions,
            colors,
            cx,
        );
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("contact-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                    .child(
                        div()
                            .py_6()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_b_1()
                            .border_color(colors.border)
                            .child(self.avatar_upload(Kind::Human, human.id.clone(), large, cx)),
                    )
                    .when(!own_card, |view| {
                        view.children(self.enrich_status(&human, colors, cx))
                    })
                    .when(!duplicates.is_empty(), |view| {
                        view.child(self.duplicates(&duplicates, colors, cx))
                    })
                    .child(self.fields(colors, window, cx))
                    .when(!notes.is_empty(), |view| {
                        view.child(summary(&human.summary, colors, cx))
                    })
                    .child(self.related_notes(&notes, window, colors, cx))
                    .child(div().h(px(384.))),
            )
            .into_any_element()
    }

    fn fields(
        &self,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Page::Person(page) = &self.page else {
            return div();
        };
        let input = |field: Field| {
            page.fields
                .iter()
                .find(|(candidate, _)| *candidate == field)
                .map(|(_, input)| input.clone())
                .unwrap()
        };
        let locale = crate::i18n::current_locale(cx);
        let single = |field: Field, label: &'static str| {
            field_row(
                field_label(crate::i18n::t_static(locale, label), colors),
                colors,
            )
            .child(input_box(input(field)))
        };
        let human = self.data.human(&page.id).cloned().unwrap_or_default();
        let company = self.company(&human, colors, cx).into_any_element();
        div()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                let picking = this.person_page().is_some_and(|page| page.picker.is_some());
                if event.keystroke.key != "tab"
                    || modifiers.control
                    || modifiers.alt
                    || modifiers.platform
                    || event.prefer_character_input
                    || picking
                {
                    return;
                }
                if modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                cx.stop_propagation();
            }))
            .child(single(Field::Name, "Name"))
            .child(single(Field::JobTitle, "Job Title"))
            .child(
                field_row(field_label(crate::i18n::t("Company", cx), colors), colors)
                    .child(company),
            )
            .child(self.entries(
                page.list(Channel::Email),
                input(Field::Email),
                colors,
                window,
                cx,
            ))
            .child(self.entries(
                page.list(Channel::Phone),
                input(Field::Phone),
                colors,
                window,
                cx,
            ))
            .child(single(Field::LinkedIn, "LinkedIn"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(colors.border)
                    .px_4()
                    .py_3()
                    .child(field_label(crate::i18n::t("Notes", cx), colors).pt_2())
                    .child(
                        text_sm(div())
                            .flex_1()
                            .min_w(FIELD_MIN_WIDTH)
                            .h(px(80.))
                            .py_2()
                            .child(input(Field::Memo)),
                    ),
            )
    }

    fn entries(
        &self,
        list: &EntryList,
        primary: Entity<TextInput>,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let channel = list.channel;
        let (add_id, add, remove) = match channel {
            Channel::Email => (
                "add-email",
                crate::i18n::t_resolved("Add email", cx),
                crate::i18n::t_resolved("Remove email", cx),
            ),
            Channel::Phone => (
                "add-phone",
                crate::i18n::t_resolved("Add phone", cx),
                crate::i18n::t_resolved("Remove phone", cx),
            ),
        };
        let primary = field_row(
            self.label_select(
                channel,
                LabelTarget::Primary,
                list.label.as_ref(),
                colors,
                window,
                cx,
            ),
            colors,
        )
        .child(input_box(primary));
        let rows = list
            .rows
            .iter()
            .map(|row| {
                let input = row.input.entity_id();
                let label = if row.committed.is_empty() {
                    field_label(label_text(channel, row.label.as_ref(), cx).0, colors)
                        .into_any_element()
                } else {
                    self.label_select(
                        channel,
                        LabelTarget::Row(input),
                        row.label.as_ref(),
                        colors,
                        window,
                        cx,
                    )
                };
                field_row(label, colors).child(
                    div()
                        .flex_1()
                        .min_w(FIELD_MIN_WIDTH)
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(input_box(row.input.clone()).min_w_0())
                        .child(
                            icon_button(
                                SharedString::from(format!("remove-entry-{input}")),
                                "chat/XIcon.svg",
                                14.,
                                colors,
                            )
                            .a11y_button(remove.text)
                            .a11y_language(remove.locale)
                            .size(px(24.))
                            .tab_index(0)
                            .focus_visible(move |style| style.bg(colors.accent))
                            .on_click(cx.listener(
                                move |this, event: &gpui::ClickEvent, _, cx| {
                                    if event.click_count() == 1 {
                                        this.remove_entry(input, cx);
                                    }
                                },
                            )),
                        ),
                )
            })
            .collect::<Vec<_>>();
        div()
            .child(primary)
            .children(rows)
            .child(match &list.draft {
                Some(row) => field_row(field_label(channel.name(cx).text, colors), colors)
                    .child(input_box(row.input.clone())),
                None => field_row(field_label("", colors), colors).child(
                    div().flex_auto().min_w(FIELD_MIN_WIDTH).flex().child(
                        Button::new(add_id, ButtonVariant::Muted, &colors)
                            .debug_selector(move || add_id.into())
                            .a11y_button(add.text)
                            .a11y_language(add.locale)
                            .tab_index(0)
                            .ml(px(-12.))
                            .h_auto()
                            .min_h(BUTTON_HEIGHT)
                            .min_w_0()
                            .flex_shrink_1()
                            .py_1()
                            .whitespace_normal()
                            .child(div().min_w_0().child(wrapped_text(add.text)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add_entry(channel, window, cx)
                            })),
                    ),
                ),
            })
    }

    fn label_select(
        &self,
        channel: Channel,
        target: LabelTarget,
        label: Option<&SharedString>,
        colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = match (target, channel) {
            (LabelTarget::Primary, Channel::Email) => SharedString::from("email-label"),
            (LabelTarget::Primary, Channel::Phone) => "phone-label".into(),
            (LabelTarget::Row(input), _) => format!("entry-label-{input}").into(),
        };
        let menu_id = SharedString::from(format!("{id}-menu"));
        let highlighted = self
            .person_page_ref()
            .and_then(|page| page.label_menu.as_ref())
            .filter(|menu| menu.channel == channel && menu.target == target)
            .map(|menu| menu.highlighted);
        let connection = highlighted.map(|_| controls::connection(menu_id.clone(), window, cx));
        let focus = window
            .use_keyed_state(SharedString::from(format!("{id}-focus")), cx, |_, cx| {
                cx.focus_handle().tab_index(0).tab_stop(true)
            })
            .read(cx)
            .clone();
        let name = channel.name(cx);
        let (text, locale) = label_text(channel, label, cx);
        let current = label.cloned();
        let trigger = text_sm(div())
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .role(gpui::Role::ComboBox)
            .aria_label(name.text)
            .when(label.is_some(), |trigger| trigger.aria_value(text.clone()))
            .aria_expanded(connection.is_some())
            .a11y_language(locale)
            .track_focus(&focus)
            .w_full()
            .min_h(px(32.))
            .pl_3()
            .pr(px(6.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(2.))
            .rounded(radius::WRAPPING_FIELD)
            .text_color(colors.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(colors.accent))
            .focus_visible(move |style| style.bg(colors.accent))
            .when(connection.is_some(), |trigger| trigger.opacity(0.))
            .child(div().min_w_0().child(wrapped_text(text.clone())))
            .child(controls::icon(
                "ArrowDown01Icon.svg",
                14.,
                colors.muted_foreground,
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                focus.focus(window, cx);
                this.open_labels(channel, target, current.as_deref(), cx);
            }));
        let menu = connection.map(|connection| {
            let options = std::iter::once((None, name)).chain(
                channel
                    .labels()
                    .iter()
                    .filter_map(|known| Some((Some(*known), label_name(known, cx)?))),
            );
            controls::connected_panel(
                connection,
                label.map(|_| text),
                name.text,
                &colors,
                cx.listener(|this, _, _, cx| {
                    this.close_labels();
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .w_auto()
            .child(
                div()
                    .id("entry-label-options")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(options.enumerate().map(|(index, (known, option))| {
                        controls::select_item(
                            ("entry-label-option", index),
                            option.text.into(),
                            known == label.map(AsRef::as_ref),
                            &colors,
                        )
                        .a11y_language(option.locale)
                        .whitespace_nowrap()
                        .when(highlighted == Some(index), |item| {
                            item.bg(colors.accent).aria_active_descendant()
                        })
                        .child(option.text)
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered
                                && let Some(menu) =
                                    this.person_page().and_then(|page| page.label_menu.as_mut())
                            {
                                menu.highlighted = index;
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.choose_label(index, cx)))
                    })),
            )
        });
        div()
            .relative()
            .flex_shrink_0()
            .w(LABEL_WIDTH + px(8.))
            .ml(px(-12.))
            .mr_1()
            .my(px(-2.))
            .on_key_down(cx.listener(|this, event, _, cx| this.label_key(event, cx)))
            .child(trigger)
            .child(controls::placed_dropdown(
                menu_id,
                menu,
                controls::Placement::Over {
                    above: connection.is_some_and(|connection| connection.above),
                },
                None,
                Self::close_labels,
                window,
                cx,
            ))
            .into_any_element()
    }

    fn company(&self, human: &Human, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let Page::Person(page) = &self.page else {
            return div();
        };
        let organization = self.data.organization(&human.organization_id);
        let company_label = crate::i18n::t_resolved("Company", cx);
        let trigger = div()
            .id("company-trigger")
            .debug_selector(|| "company-trigger".into())
            .role(gpui::Role::ComboBox)
            .aria_label(company_label.text)
            .a11y_language(company_label.locale)
            .aria_value(
                organization
                    .filter(|o| !o.name.is_empty())
                    .map(|o| o.name.clone())
                    .unwrap_or_else(|| "Select company".into()),
            )
            .mx(px(-12.))
            .px_3()
            .py_1()
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .cursor_pointer()
            .tab_index(0)
            .hover(move |style| style.bg(colors.accent))
            .focus_visible(move |style| style.bg(colors.accent))
            .on_click(cx.listener(|this, event, window, cx| {
                if this
                    .person_page()
                    .is_some_and(|page| !page.picker_dismissal.closed_by(event))
                {
                    this.open_picker(window, cx)
                }
            }))
            .map(
                |trigger| match organization.filter(|o| !o.name.is_empty()) {
                    Some(organization) => trigger
                        .child(
                            text_sm(div())
                                .min_w_0()
                                .truncate()
                                .child(organization.name.clone()),
                        )
                        .child(
                            div()
                                .id("remove-company")
                                .a11y_button("Remove company")
                                .ml_2()
                                .flex_shrink_0()
                                .group("remove-company")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_organization(String::new(), cx);
                                }))
                                .child(
                                    svg()
                                        .path("contacts/CircleMinusIcon.svg")
                                        .size(px(16.))
                                        .text_color(colors.muted_foreground)
                                        .group_hover("remove-company", |style| {
                                            style.text_color(red(600))
                                        }),
                                ),
                        ),
                    None => trigger.child(
                        text_sm(div())
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(colors.muted_foreground)
                            .child(
                                svg()
                                    .path("workspace/PlusIcon.svg")
                                    .size(px(16.))
                                    .flex_shrink_0()
                                    .text_color(colors.muted_foreground),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .child(crate::i18n::t("Add organization", cx)),
                            ),
                    ),
                },
            );
        div().flex_auto().min_w(FIELD_MIN_WIDTH).flex().child(
            div()
                .relative()
                .min_w_0()
                .child(trigger)
                .when_some(page.picker.as_ref(), |view, picker| {
                    view.child(dropdown(false, 32., self.picker(picker, colors, cx)))
                }),
        )
    }

    fn picker(
        &self,
        picker: &OrganizationPicker,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (matches, create) = self.picker_options(cx);
        let searching = !picker.search.read(cx).buffer.text.trim().is_empty();
        let option = |index: usize, cx: &mut Context<Self>| {
            div()
                .id(("organization-option", index))
                .role(gpui::Role::ListBoxOption)
                .aria_selected(picker.highlighted == Some(index))
                .w_full()
                .px_3()
                .py_2()
                .flex()
                .items_center()
                .text_size(px(14.))
                .line_height(px(20.))
                .cursor_pointer()
                .when(picker.highlighted == Some(index), |view| {
                    view.bg(colors.muted)
                })
                .when(picker.highlighted != Some(index), |view| {
                    view.hover(move |style| style.bg(colors.accent))
                })
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered
                        && let Some(picker) =
                            this.person_page().and_then(|page| page.picker.as_mut())
                    {
                        picker.highlighted = Some(index);
                        cx.notify();
                    }
                }))
        };
        let list = div()
            .id("organization-options")
            .w_full()
            .flex()
            .flex_col()
            .rounded(floating::inner_radius(PICKER_PADDING))
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .children(matches.iter().enumerate().map(|(index, (id, name))| {
                let id = id.to_string();
                option(index, cx)
                    .aria_label(name.clone())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_organization(id.clone(), cx)),
                    )
                    .child(
                        div()
                            .mr_2()
                            .size(px(20.))
                            .rounded(radius::FULL)
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(colors.muted)
                            .child(
                                svg()
                                    .path("contacts/Building03Icon.svg")
                                    .size(px(12.))
                                    .text_color(colors.foreground),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(name.clone()),
                    )
            }))
            .when_some(create, |list, name| {
                let index = matches.len();
                let label = name.clone();
                list.child(
                    option(index, cx)
                        .aria_label(format!("Create {label}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.create_organization(name.clone(), cx)
                        }))
                        .child(
                            div()
                                .mr_2()
                                .size(px(20.))
                                .rounded(radius::FULL)
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(colors.accent)
                                .child(text_xs(div()).child("+")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .font_weight(crate::ui::theme::MEDIUM)
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t("Create", cx))
                                .child(
                                    div()
                                        .max_w(px(140.))
                                        .truncate()
                                        .text_color(colors.foreground)
                                        .child(format!("\"{label}\"")),
                                ),
                        ),
                )
            });
        floating::ring(colors)
            .w(px(288.))
            .id("organization-picker")
            .occlude()
            .on_mouse_down_out(cx.listener(|this, event, _, cx| {
                if let Some(page) = this.person_page() {
                    page.picker = None;
                    page.picker_dismissal.record(event);
                }
                cx.notify();
            }))
            .child(
                floating::menu(colors).p(PICKER_PADDING).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            text_sm(div())
                                .font(crate::ui::theme::heading_font())
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t("Organization", cx)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py(px(4.))
                                        .rounded(radius::FULL)
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .border_1()
                                        .border_color(colors.border)
                                        .bg(colors.muted)
                                        .on_key_down(cx.listener(
                                            |this, event: &KeyDownEvent, _, cx| {
                                                match event.keystroke.key.as_str() {
                                                    "down" => this.move_highlight(true, cx),
                                                    "up" => this.move_highlight(false, cx),
                                                    "escape" => {
                                                        if let Some(page) = this.person_page() {
                                                            page.picker = None;
                                                        }
                                                        cx.notify();
                                                    }
                                                    _ => return,
                                                }
                                                cx.stop_propagation();
                                            },
                                        ))
                                        .child(
                                            svg()
                                                .path("Search01Icon.svg")
                                                .size(px(16.))
                                                .flex_shrink_0()
                                                .text_color(colors.muted_foreground),
                                        )
                                        .child(
                                            div().flex_1().min_w_0().child(picker.search.clone()),
                                        ),
                                )
                                .when(searching || !matches.is_empty(), |view| {
                                    view.child(if searching {
                                        list
                                    } else {
                                        list.max_h(px(240.)).overflow_y_scroll()
                                    })
                                }),
                        ),
                ),
            )
    }

    fn duplicates(
        &self,
        duplicates: &[Human],
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let many = duplicates.len() > 1;
        let selected = self
            .person_page_ref()
            .map(|page| page.id.to_string())
            .unwrap_or_default();
        div()
            .px_6()
            .py_4()
            .border_b_1()
            .border_color(colors.border)
            .bg(red(50))
            .child(
                text_sm(div())
                    .mb_1()
                    .font(crate::ui::theme::heading_font())
                    .text_color(red(900))
                    .child(if many {
                        "Duplicate Contacts Found"
                    } else {
                        "Duplicate Contact Found"
                    }),
            )
            .child(text_sm(div()).mb_3().text_color(red(800)).child(format!(
                "{} with the same name or email {}. Merge to consolidate all related notes and information.",
                if many {
                    format!("{} contacts", duplicates.len())
                } else {
                    "Another contact".into()
                },
                if many { "exist" } else { "exists" },
            )))
            .child(div().flex().flex_col().gap_2().children(duplicates.iter().map(|duplicate| {
                let duplicate_id = duplicate.id.to_string();
                let selected = selected.clone();
                div()
                    .p_2()
                    .rounded(radius::LG)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.muted)
                    .child(
                        div()
                            .flex_auto()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(avatar::person(duplicate.avatar.as_ref(), &duplicate.avatar_name(), 32.))
                            .child(
                                div()
                                    .min_w_0()
                                    .child(
                                        text_sm(div())
                                            .truncate()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .text_color(colors.foreground)
                                            .child(if duplicate.name.is_empty() {
                                                SharedString::from("Unnamed Contact")
                                            } else {
                                                duplicate.name.clone()
                                            }),
                                    )
                                    .child(
                                        text_xs(div())
                                            .truncate()
                                            .text_color(colors.muted_foreground)
                                            .child(duplicate.email.clone()),
                                    ),
                            ),
                    )
                    .child(
                        Button::new(
SharedString::from(format!("merge-{duplicate_id}")),
ButtonVariant::Primary,
&colors,
)
.label(crate::i18n::t("Merge", cx))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.write(
                                    Write::Merge {
                                        selected: selected.clone(),
                                        duplicate: duplicate_id.clone(),
                                    },
                                    cx,
                                )
                            })),
                    )
            })))
    }

    fn person_page_ref(&self) -> Option<&PersonPage> {
        match &self.page {
            Page::Person(page) => Some(page),
            _ => None,
        }
    }

    pub(super) fn load_crm(&mut self, cx: &mut Context<Self>) {
        let service = crate::product::integrations::installed(cx)
            .filter(|_| crate::product::account::current(cx).signed_in());
        let Some(service) = service else {
            self.crm.connected = Some(false);
            return;
        };
        self.crm.connected = None;
        let request = service.connections();
        cx.spawn(async move |this, cx| {
            let connected = request
                .await
                .is_ok_and(|connections| !crate::product::crm::connected(&connections).is_empty());
            let _ = this.update(cx, |this, cx| {
                this.crm.connected = Some(connected);
                cx.notify();
            });
        })
        .detach();
    }

    fn enrich_contact(&mut self, human: Human, cx: &mut Context<Self>) {
        let Some(service) = crate::product::integrations::installed(cx) else {
            return;
        };
        if self.crm.pending.is_some() {
            return;
        }
        let person = crate::product::crm::Person {
            id: human.id.to_string(),
            name: human.name.to_string(),
            email: human.email.to_string(),
            organization_id: human.organization_id.to_string(),
            job_title: human.job_title.to_string(),
            phone: human.phone.to_string(),
            linkedin: human.linkedin.to_string(),
        };
        let id = person.id.clone();
        let before = person.clone();
        let owner = self.owner().to_string();
        let runtime = self.runtime.clone();
        self.crm.pending = Some(id.clone());
        self.crm.result = None;
        cx.spawn(async move |this, cx| {
            let result =
                crate::product::crm::enrich(service.as_ref(), &runtime, person, owner).await;
            let _ = this.update(cx, |this, cx| {
                this.crm.pending = None;
                if let (
                    Ok(crate::product::crm::Outcome::Matched { changes, .. }),
                    Page::Person(page),
                ) = (&result, &this.page)
                    && page.id.as_ref() == id
                {
                    for (field, value, original) in [
                        (Field::Name, &changes.name, &before.name),
                        (Field::Email, &changes.email, &before.email),
                        (Field::JobTitle, &changes.job_title, &before.job_title),
                        (Field::Phone, &changes.phone, &before.phone),
                        (
                            Field::LinkedIn,
                            &changes.linkedin_username,
                            &before.linkedin,
                        ),
                    ] {
                        if let (Some(value), Some((_, input))) =
                            (value, page.fields.iter().find(|(f, _)| *f == field))
                            && input.read(cx).buffer.text == *original
                        {
                            input.update(cx, |input, cx| input.set_text(value.clone(), cx));
                        }
                    }
                }
                this.crm.result = Some((id, result.map_err(|error| error.to_string())));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn enrich_status(
        &self,
        human: &Human,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (id, result) = self.crm.result.as_ref()?;
        if id.as_str() != human.id.as_ref() {
            return None;
        }
        let link = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .a11y_button(label)
                .underline()
                .cursor_pointer()
                .child(label)
        };
        let body = match result {
            Err(error) => text_xs(div())
                .text_color(colors.alert_foreground)
                .child(error.clone())
                .into_any_element(),
            Ok(outcome) => {
                let (text, settings) = crate::product::crm::outcome_text(outcome);
                let record = match outcome {
                    crate::product::crm::Outcome::Matched { contact, .. } => contact.url.clone(),
                    _ => None,
                };
                text_xs(div())
                    .flex()
                    .flex_wrap()
                    .gap_x_1()
                    .text_color(colors.muted_foreground)
                    .child(text)
                    .when_some(settings, |view, label| {
                        view.child(link("crm-open-settings", label).on_click(
                            cx.listener(|_, _, _, cx| cx.emit(ContactsEvent::OpenSettings("crm"))),
                        ))
                    })
                    .when_some(record, |view, url| {
                        view.child(
                            link("crm-open-record", crate::i18n::t("Open record", cx))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    })
                    .into_any_element()
            }
        };
        Some(
            div()
                .px_4()
                .py_3()
                .border_b_1()
                .border_color(colors.border)
                .child(body)
                .into_any_element(),
        )
    }

    fn self_toggle(
        &self,
        human: &Human,
        is_self: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label = crate::i18n::t_resolved(if is_self { "Not me" } else { "This is me" }, cx);
        let id = human.id.clone();
        let foreground = colors.foreground;
        text_xs(div())
            .id("contact-this-is-me")
            .debug_selector(|| "contact-this-is-me".into())
            .a11y_button(label.text)
            .a11y_language(label.locale)
            .h(BUTTON_HEIGHT)
            .px_3()
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .gap_1p5()
            .font_weight(crate::ui::theme::MEDIUM)
            .border_1()
            .border_color(colors.border)
            .cursor_pointer()
            .when_else(
                is_self,
                |button| {
                    button
                        .bg(colors.secondary)
                        .text_color(colors.secondary_foreground)
                        .hover(move |style| style.bg(colors.accent).text_color(foreground))
                },
                |button| {
                    button
                        .text_color(colors.muted_foreground)
                        .hover(move |style| style.bg(colors.accent).text_color(foreground))
                },
            )
            .child(
                svg()
                    .path(if is_self {
                        "product/CheckIcon.svg"
                    } else {
                        "product/UserIcon.svg"
                    })
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(if is_self {
                        colors.secondary_foreground
                    } else {
                        colors.muted_foreground
                    }),
            )
            .child(label.text)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_self_human((!is_self).then(|| id.clone()), cx);
            }))
    }

    fn enrich(&self, human: &Human, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let loading = self.crm.connected.is_none();
        let connected = self.crm.connected == Some(true);
        let pending = self.crm.pending.as_deref() == Some(human.id.as_ref());
        let enabled = connected && !loading && !pending;
        let prompt = !loading && !connected;
        let foreground = colors.foreground;
        let human = human.clone();
        div()
            .id("enrich-contact")
            .debug_selector(|| "enrich-contact".into())
            .relative()
            .min_w_0()
            .flex()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.prompt = *hovered && prompt;
                cx.notify();
            }))
            .child(
                text_xs(div())
                    .id("enrich-contact-button")
                    .a11y_button(crate::i18n::t("Enrich contact from CRM", cx))
                    .a11y_disabled(!enabled)
                    .group("enrich-contact-button")
.min_h(BUTTON_HEIGHT)
                    .min_w_0()
                    .py_1()
                    .px_3()
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .gap_2()
                    .font_weight(crate::ui::theme::MEDIUM)
                    .text_color(colors.muted_foreground)
                    .when(!enabled, |button| button.opacity(0.5))
                    .when(enabled, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(colors.accent).text_color(foreground))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.enrich_contact(human.clone(), cx)
                            }))
                    })
                    .child(if pending {
                        crate::product::local::imports_view::spinner(
                            "enrich-spinner",
                            16.,
                            colors.muted_foreground,
                        )
                    } else {
                        svg()
                            .path("chat/SparkleIcon.svg")
                            .size(px(16.))
                            .flex_shrink_0()
                            .text_color(colors.muted_foreground)
                            .group_hover("enrich-contact-button", |style| {
                                style.text_color(foreground)
                            })
                            .into_any_element()
                    })
                    .child(div().min_w_0().child(wrapped_text(crate::i18n::t("Enrich", cx)))),
            )
            .when(self.prompt, |view| {
                view.child(dropdown(
true,
42.,
text_sm(div())
.relative()
.w(px(288.))
                        .px_3()
                        .py(px(10.))
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.popover)
                        .text_color(colors.popover_foreground)
                        .shadow_sm()
                        .child(
                            svg()
                                .path("contacts/PopoverArrow.svg")
                                .absolute()
                                .top(px(-9.))
                                .right(px(14.))
                                .w(px(17.))
                                .h(px(9.))
                                .text_color(colors.border),
                        )
                        .child(
                            svg()
                                .path("contacts/PopoverArrow.svg")
                                .absolute()
                                .top(px(-7.5))
                                .right(px(15.5))
                                .w(px(14.))
                                .h(px(8.5))
                                .text_color(colors.popover),
                        )
                        .child(
                            div()
                                .font(crate::ui::theme::heading_font())
                                .child(crate::i18n::t("Connect a CRM", cx)),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .line_height(px(19.25))
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t(
                                    "Connect a CRM in Settings › Integrations › CRM to enrich contacts.",
                                    cx,
                                )),
                        ),
                ))
            })
    }

    fn related_notes(
        &self,
        notes: &[RelatedNote],
        window: &Window,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Page::Person(page) = &self.page else {
            return div();
        };
        let search = page.notes_search.read(cx).buffer.text.clone();
        let focused = page.notes_search.focus_handle(cx).is_focused(window);
        let visible = visible_notes(notes, &search, page.notes_newest);
        div()
            .p_6()
            .child(
                div()
                    .mb_3()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_1()
                    .gap_y_2()
                    .child(
                        text_sm(div())
                            .debug_selector(|| "related-notes-heading".into())
                            .min_w_0()
                            .font(crate::ui::theme::heading_font())
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t("Related Notes", cx)),
                    )
                    .when(notes.len() > 1, |view| {
                        let newest = page.notes_newest;
                        let sort_options = crate::i18n::t_resolved("Sort options", cx);
                        view.child(
                            div()
                                .relative()
                                .child(
                                    menu_trigger(
                                        "related-sort",
                                        "contacts/ArrowUpDownIcon.svg",
                                        15.,
                                        page.notes_menu,
                                        colors,
                                    )
                                    .a11y_button(sort_options.text)
                                    .a11y_language(sort_options.locale)
                                    .aria_expanded(page.notes_menu)
                                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                                        window.prevent_default()
                                    })
                                    .on_click(cx.listener(
                                        |this, event, window, cx| {
                                            let Some(page) = this.person_page() else {
                                                return;
                                            };
                                            if page.notes_menu {
                                                this.dismiss_menu(window, cx);
                                            } else if !page.notes_dismissal.closed_by(event) {
                                                page.notes_menu = true;
                                                this.menu_focus.open(
                                                    Self::dismiss_menu,
                                                    window,
                                                    cx,
                                                );
                                            }
                                            cx.notify();
                                        },
                                    )),
                                )
                                .when(page.notes_menu, |view| {
                                    view.child(dropdown(
                                        false,
                                        32.,
                                        floating::ring(colors)
                                            .min_w(px(128.))
                                            .id(&self.menu_focus.handle)
                                            .debug_selector(|| "related-sort-menu".into())
                                            .a11y_group(gpui::Role::Menu, sort_options.text)
                                            .a11y_language(sort_options.locale)
                                            .track_focus(&self.menu_focus.handle)
                                            .on_key_down(cx.listener(Self::menu_key))
                                            .occlude()
                                            .on_mouse_down_out(cx.listener(
                                                |this, event, window, cx| {
                                                    this.dismiss_menu(window, cx);
                                                    if let Some(page) = this.person_page() {
                                                        page.notes_dismissal.record(event);
                                                    }
                                                },
                                            ))
                                            .child(
                                                floating::menu(colors).children(
                                                    [(true, "Newest"), (false, "Oldest")]
                                                        .into_iter()
                                                        .map(|(value, label)| {
                                                            radio_item(
                                                                SharedString::from(format!(
                                                                    "related-{label}"
                                                                )),
                                                                crate::i18n::t(label, cx),
                                                                newest == value,
                                                                false,
                                                                colors,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    if let Some(page) =
                                                                        this.person_page()
                                                                    {
                                                                        page.notes_newest = value;
                                                                    }
                                                                    this.dismiss_menu(window, cx);
                                                                },
                                                            ))
                                                        }),
                                                ),
                                            ),
                                    ))
                                }),
                        )
                    })
                    .child(self.notes_search(&search, focused, colors, cx)),
            )
            .map(|view| {
                if notes.is_empty() && self.notes_failed {
                    view
                } else if visible.is_empty() {
                    view.child(
                        text_sm(div())
                            .px_2()
                            .py_2()
                            .text_color(colors.muted_foreground)
                            .child(if notes.is_empty() {
                                crate::i18n::t("No related notes found", cx)
                            } else {
                                crate::i18n::t("No results found.", cx)
                            }),
                    )
                } else {
                    view.children(visible.into_iter().map(|note| {
                        let id = note.id.clone();
                        let label = related_note_label(note, cx);
                        div()
                            .id(SharedString::from(format!("related-{}", note.id)))
                            .a11y_button(label.clone())
                            .w_full()
                            .px_3()
                            .py_2()
                            .rounded(radius::FULL)
                            .flex()
                            .items_center()
                            .gap_3()
                            .cursor_pointer()
                            .hover(move |style| style.bg(colors.accent))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ContactsEvent::OpenNote(desktop_runtime::SessionId(
                                    id.to_string().into(),
                                )))
                            }))
                            .child(
                                div()
                                    .size(px(6.))
                                    .rounded(radius::FULL)
                                    .flex_shrink_0()
                                    .bg(colors.muted_foreground),
                            )
                            .child(text_sm(div()).flex_1().min_w_0().truncate().child(label))
                            .when_some(note_date(&note.created_at), |view, date| {
                                view.child(
                                    text_xs(div())
                                        .flex_shrink_0()
                                        .text_color(colors.muted_foreground)
                                        .child(date),
                                )
                            })
                    }))
                }
            })
    }

    fn notes_search(
        &self,
        search: &str,
        focused: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Page::Person(page) = &self.page else {
            return div();
        };
        div()
            .debug_selector(|| "related-notes-search".into())
            .ml_auto()
            .h(px(32.))
            .flex_1()
            .min_w(px(136.))
            .max_w(px(208.))
            .px_3()
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .gap_2()
            .border_1()
            .border_color(colors.border)
            .bg(if focused {
                colors.accent
            } else {
                colors.muted.opacity(0.5)
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && let Some(page) = this.person_page()
                {
                    page.notes_search
                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                svg()
                    .path("Search01Icon.svg")
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(colors.muted_foreground),
            )
            .child(div().flex_1().min_w_0().child(page.notes_search.clone()))
            .when(!search.is_empty(), |view| {
                let clear = crate::i18n::t_resolved("Clear search", cx);
                view.child(
                    div()
                        .id("clear-related-search")
                        .a11y_button(clear.text)
                        .a11y_language(clear.locale)
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(page) = this.person_page() {
                                page.notes_search
                                    .update(cx, |input, cx| input.set_text(String::new(), cx));
                            }
                            cx.notify();
                        }))
                        .child(
                            svg()
                                .path("chat/XIcon.svg")
                                .size(px(14.))
                                .text_color(colors.muted_foreground),
                        ),
                )
            })
    }
}

fn label_text(
    channel: Channel,
    label: Option<&SharedString>,
    cx: &gpui::App,
) -> (SharedString, &'static str) {
    match label {
        None => {
            let name = channel.name(cx);
            (name.text.into(), name.locale)
        }
        Some(label) => match label_name(label, cx) {
            Some(name) => (name.text.into(), name.locale),
            None => (label.clone(), crate::i18n::current_locale(cx)),
        },
    }
}

fn field_label(label: impl IntoElement, colors: Theme) -> gpui::Div {
    text_sm(div())
        .w(LABEL_WIDTH)
        .flex_shrink_0()
        .text_color(colors.muted_foreground)
        .child(label)
}

fn field_row(label: impl IntoElement, colors: Theme) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .border_b_1()
        .border_color(colors.border)
        .px_4()
        .py_3()
        .child(label)
}

fn input_box(input: Entity<TextInput>) -> gpui::Div {
    div()
        .flex_1()
        .min_w(FIELD_MIN_WIDTH)
        .h(px(28.))
        .flex()
        .items_center()
        .child(input)
}

fn summary(facts: &[SharedString], colors: Theme, cx: &gpui::App) -> impl IntoElement {
    div()
        .p_6()
        .border_b_1()
        .border_color(colors.border)
        .child(
            div().mb_3().flex().items_center().gap_2().child(
                text_sm(div())
                    .font(crate::ui::theme::heading_font())
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t("Summary", cx)),
            ),
        )
        .child(
            div()
                .p_4()
                .rounded(radius::LG)
                .border_1()
                .border_color(colors.border)
                .bg(colors.muted)
                .map(|view| {
                    if facts.is_empty() {
                        view.child(
                            div()
                                .text_size(px(14.))
                                .line_height(px(22.75))
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t(SUMMARY_PLACEHOLDER, cx)),
                        )
                    } else {
                        view.child(div().flex().flex_col().children(facts.iter().map(|fact| {
                            div()
                                .flex()
                                .text_size(px(14.))
                                .line_height(px(22.75))
                                .text_color(colors.foreground)
                                .child(
                                    div()
                                        .w(px(20.))
                                        .h(px(22.75))
                                        .flex_shrink_0()
                                        .pl(px(3.5))
                                        .flex()
                                        .items_center()
                                        .child(
                                            div()
                                                .size(px(5.))
                                                .rounded(radius::FULL)
                                                .bg(colors.foreground),
                                        ),
                                )
                                .child(div().flex_1().min_w_0().child(fact.clone()))
                        })))
                    }
                }),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use desktop_runtime::{Profile, RuntimeHandle};

    use super::{
        super::data::{ContactsData, Organization, Selection},
        *,
    };

    #[gpui::test]
    fn a_refreshed_contact_replaces_untouched_inputs_and_keeps_edits(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let cx = cx.add_empty_window();
        let contacts = cx.update(|_, cx| cx.new(|cx| Contacts::new(runtime.clone(), cx)));
        let before = Human {
            id: "ada".into(),
            name: "Ada".into(),
            memo: "Met at the offsite".into(),
            ..Human::default()
        };
        let merged = Human {
            memo: "Met at the offsite, Prefers email".into(),
            job_title: "Engineer".into(),
            ..before.clone()
        };
        let show = |contacts: &mut Contacts,
                    human: &Human,
                    window: &mut Window,
                    cx: &mut Context<Contacts>| {
            contacts.data = Arc::new(ContactsData {
                humans: vec![human.clone()],
                ..ContactsData::default()
            });
            contacts.sync_page(window, cx);
        };
        let input = |contacts: &Contacts, field: Field| {
            let Page::Person(page) = &contacts.page else {
                panic!("the person page is shown");
            };
            page.fields
                .iter()
                .find(|(f, _)| *f == field)
                .unwrap()
                .1
                .clone()
        };
        cx.update(|window, cx| {
            contacts.update(cx, |contacts, cx| {
                contacts.selected = Some(Selection::Person("ada".into()));
                show(contacts, &before, window, cx);
                input(contacts, Field::Phone)
                    .update(cx, |input, cx| input.set_text("555".into(), cx));
                show(contacts, &merged, window, cx);
                let text = |field| input(contacts, field).read(cx).buffer.text.to_string();
                assert_eq!(text(Field::Memo), merged.memo.as_ref());
                assert_eq!(text(Field::JobTitle), "Engineer");
                assert_eq!(text(Field::Phone), "555");
            })
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_owner_card_is_edited_in_contacts(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| Contacts::new(runtime.clone(), cx));
        cx.simulate_resize(gpui::size(px(800.), px(600.)));
        cx.update(|window, cx| {
            view.update(cx, |contacts, cx| {
                contacts.data = Arc::new(ContactsData {
                    humans: vec![Human {
                        id: "me".into(),
                        name: "Ada".into(),
                        ..Human::default()
                    }],
                    local_owner: "me".into(),
                    ..ContactsData::default()
                });
                contacts.selected = Some(Selection::Person("me".into()));
                contacts.sync_page(window, cx);
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let name = view.read_with(cx, |contacts, _| {
            let Page::Person(page) = &contacts.page else {
                panic!("the owner card is shown");
            };
            page.fields[0].1.clone()
        });
        cx.update(|window, cx| focus_input(&name, window, cx));
        cx.simulate_keystrokes("end space L o v e l a c e");
        let typed = name.read_with(cx, |input, _| input.buffer.text.to_string());
        assert_eq!(typed, "Ada Lovelace");
    }

    #[gpui::test]
    fn narrow_contacts_keep_the_related_notes_heading_and_search_in_view(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new("fi")));
        let (view, cx) = cx.add_window_view(|_, cx| Contacts::new(runtime.clone(), cx));
        cx.update(|window, cx| {
            view.update(cx, |contacts, cx| {
                contacts.data = Arc::new(ContactsData {
                    humans: vec![Human {
                        id: "ada".into(),
                        name: "Ada".into(),
                        ..Human::default()
                    }],
                    ..ContactsData::default()
                });
                contacts.selected = Some(Selection::Person("ada".into()));
                contacts.sync_page(window, cx);
                let Page::Person(page) = &mut contacts.page else {
                    panic!("the person page is shown");
                };
                page.notes = Some(
                    ["first", "second"]
                        .map(|id| RelatedNote {
                            id: id.into(),
                            title: id.into(),
                            created_at: "2026-12-01T09:00:00Z".into(),
                        })
                        .into(),
                );
            })
        });
        for width in [218., 291., 500.] {
            cx.simulate_resize(gpui::size(px(width), px(1200.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            for part in ["related-notes-heading", "related-notes-search"] {
                let bounds = cx.debug_bounds(part).unwrap();
                assert!(
                    bounds.left() >= px(24.) && bounds.right() <= px(width - 24.),
                    "{part} at {width}: {bounds:?}"
                );
            }
            let search = cx.debug_bounds("related-notes-search").unwrap();
            assert!(search.size.width >= px(136.), "{width}: {search:?}");
        }
    }

    #[gpui::test]
    fn narrow_contacts_keep_actions_clear_of_the_name_and_sort_labels_whole(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(runtime.shutdown()).unwrap();
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::new("el")));
        let (view, cx) = cx.add_window_view(|_, cx| Contacts::new(runtime.clone(), cx));
        cx.update(|window, cx| {
            view.update(cx, |contacts, cx| {
                contacts.data = Arc::new(ContactsData {
                    humans: vec![Human {
                        id: "ada".into(),
                        name: "Ada".into(),
                        organization_id: "northwind".into(),
                        ..Human::default()
                    }],
                    organizations: vec![Organization {
                        id: "northwind".into(),
                        name: "Northwind Traders".into(),
                        ..Organization::default()
                    }],
                    ..ContactsData::default()
                });
                contacts.selected = Some(Selection::Person("ada".into()));
                contacts.sync_page(window, cx);
                let Page::Person(page) = &mut contacts.page else {
                    panic!("the person page is shown");
                };
                page.notes = Some(
                    ["first", "second"]
                        .map(|id| RelatedNote {
                            id: id.into(),
                            title: id.into(),
                            created_at: "2026-12-01T09:00:00Z".into(),
                        })
                        .into(),
                );
                page.notes_menu = true;
            })
        });
        for (locale, width) in [
            ("el", 218.),
            ("el", 291.),
            ("el", 500.),
            ("is", 200.),
            ("ru", 190.),
        ] {
            cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new(locale)));
            cx.simulate_resize(gpui::size(px(width), px(1200.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let identity = cx.debug_bounds("contact-identity").unwrap();
            for part in [
                "contact-this-is-me",
                "enrich-contact",
                "contact-options",
                "company-trigger",
                "add-email",
                "related-sort-menu",
            ] {
                let bounds = cx.debug_bounds(part).unwrap();
                assert!(
                    bounds.left() >= px(0.) && bounds.right() <= px(width),
                    "{part} in {locale} at {width}: {bounds:?}"
                );
                assert!(
                    !bounds.intersects(&identity),
                    "{part} in {locale} at {width}: {bounds:?} covers {identity:?}"
                );
            }
            let mut label_width = |label: &'static str, size: f32| {
                cx.update(|window, cx| {
                    let label = crate::i18n::t(label, cx);
                    let run = window.text_style().to_run(label.len());
                    window
                        .text_system()
                        .shape_line(label.into(), px(size), &[run], None)
                        .width
                })
            };
            let newest = label_width("Newest", 14.);
            let actions = [
                ("add-email", label_width("Add email", 12.) + px(24.)),
                ("enrich-contact", label_width("Enrich", 12.) + px(48.)),
            ];
            for (part, needed) in actions {
                let bounds = cx.debug_bounds(part).unwrap();
                assert!(
                    bounds.size.width >= needed || bounds.size.height > BUTTON_HEIGHT,
                    "{part} in {locale} at {width}: {bounds:?} cuts a label needing {needed:?}"
                );
            }
            let menu = cx.debug_bounds("related-sort-menu").unwrap();
            assert!(
                menu.size.width >= newest + px(44.),
                "{locale} at {width}: {menu:?} cuts a {newest:?} label"
            );
        }
    }
}
