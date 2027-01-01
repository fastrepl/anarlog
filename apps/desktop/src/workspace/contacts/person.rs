use std::sync::{Arc, Mutex};

use gpui::{
    AnyElement, Context, Entity, EntityId, Focusable, KeyDownEvent, MouseButton, Pixels,
    SharedString, Subscription, Window, div, prelude::*, px, svg,
};

use super::{
    Contacts, ContactsEvent, Dismissal, Page, avatar,
    data::{Human, RelatedNote, note_date, visible_notes},
    dropdown, focus_input, icon_button, menu_trigger,
    ops::{EmailRows, Field, Kind, Write},
    radio_item, red, related_note_label, text_sm, text_xs,
};
use crate::ui::a11y::Accessible;
use crate::ui::{
    components::{BUTTON_HEIGHT, Button, ButtonVariant, floating},
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
    wrapped_text::wrapped_text,
};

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

pub(super) const FIELD_MIN_WIDTH: Pixels = px(140.);
const PICKER_PADDING: Pixels = px(12.);
const SUMMARY_PLACEHOLDER: &str = "AI-generated summary of all interactions and notes with this contact will appear here. This will synthesize key discussion points, action items, and relationship context across all meetings and notes.";

struct EmailRow {
    committed: SharedString,
    refused: Option<SharedString>,
    saving: usize,
    input: Entity<TextInput>,
    _subscriptions: [Subscription; 2],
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
    emails: Vec<EmailRow>,
    email_rows: Arc<Mutex<EmailRows>>,
    new_email: Option<EmailRow>,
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
                let id = human.id.clone();
                subscriptions.push(cx.subscribe(&input, move |this, input, event, cx| {
                    if matches!(event, InputEvent::Changed) {
                        let value = input.read(cx).buffer.text.clone();
                        this.write(
                            Write::UpdateHuman {
                                id: id.to_string(),
                                field,
                                value,
                            },
                            cx,
                        );
                    }
                }));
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
            emails: Vec::new(),
            email_rows: Arc::default(),
            new_email: None,
            notes: None,
            notes_search,
            notes_newest: true,
            notes_menu: false,
            notes_dismissal: Dismissal::default(),
            picker: None,
            picker_dismissal: Dismissal::default(),
            _subscriptions: subscriptions,
        };
        page.sync_emails(human, window, cx);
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

    pub fn sync_emails(&mut self, human: &Human, window: &mut Window, cx: &mut Context<Contacts>) {
        self.match_emails(human, window, cx);
        *self.email_rows.lock().unwrap() = EmailRows::new(
            self.emails
                .iter()
                .filter(|row| !row.committed.is_empty())
                .map(|row| (row.input.entity_id().as_u64(), row.committed.to_string())),
        );
    }

    fn match_emails(&mut self, human: &Human, window: &mut Window, cx: &mut Context<Contacts>) {
        if self
            .emails
            .iter()
            .map(|row| &row.committed)
            .filter(|email| !email.is_empty())
            .eq(human.additional_emails.iter())
        {
            return;
        }
        let mut previous = std::mem::take(&mut self.emails);
        self.emails = human
            .additional_emails
            .iter()
            .map(
                |email| match previous.iter().position(|row| &row.committed == email) {
                    Some(index) => previous.remove(index),
                    None => email_row(email.clone(), window, cx),
                },
            )
            .collect();
        self.emails
            .extend(previous.into_iter().filter(|row| row.committed.is_empty()));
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

fn email_row(value: SharedString, window: &mut Window, cx: &mut Context<Contacts>) -> EmailRow {
    let input = cx.new(|cx| {
        let mut input = TextInput::new("jane@example.com", cx)
            .inline()
            .label(crate::i18n::t("Email", cx));
        input.set_text(value.to_string(), cx);
        input
    });
    let entity = input.entity_id();
    let handle = input.focus_handle(cx);
    let blur = cx.on_focus_out(&handle, window, move |this, _, _, cx| {
        this.commit_email(entity, cx)
    });
    let submit = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
        if matches!(event, InputEvent::Submitted) {
            if let Some(page) = this.person_page()
                && let Some(row) = page.emails.iter_mut().find(|row| row.input == *input)
            {
                row.refused = None;
            }
            this.focus.focus(window, cx);
        }
    });
    EmailRow {
        committed: value,
        refused: None,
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

    fn commit_email(&mut self, input: EntityId, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        if page
            .new_email
            .as_ref()
            .is_some_and(|row| row.input.entity_id() == input)
        {
            let mut row = page.new_email.take().unwrap();
            let email = row.input.read(cx).buffer.text.trim().to_owned();
            if !email.is_empty() {
                row.input
                    .update(cx, |input, cx| input.set_text(email.clone(), cx));
                let write = Self::save_email(page, &mut row, email);
                page.emails.push(row);
                self.write(write, cx);
            }
            cx.notify();
            return;
        }
        let Some(index) = page
            .emails
            .iter()
            .position(|row| row.input.entity_id() == input)
        else {
            return;
        };
        let email = page.emails[index]
            .input
            .read(cx)
            .buffer
            .text
            .trim()
            .to_owned();
        if page.emails[index]
            .refused
            .as_ref()
            .is_some_and(|refused| *refused == email)
        {
            return;
        }
        if page.emails[index].committed == email {
            if email.is_empty() {
                page.emails.remove(index);
                cx.notify();
            }
            return;
        }
        let mut row = page.emails.remove(index);
        let write = Self::save_email(page, &mut row, email.clone());
        if !email.is_empty() {
            row.input.update(cx, |input, cx| input.set_text(email, cx));
            page.emails.insert(index, row);
        }
        self.write(write, cx);
        cx.notify();
    }

    fn remove_email(&mut self, input: EntityId, cx: &mut Context<Self>) {
        let Some(page) = self.person_page() else {
            return;
        };
        let Some(index) = page
            .emails
            .iter()
            .position(|row| row.input.entity_id() == input)
        else {
            return;
        };
        let mut row = page.emails.remove(index);
        let write = Self::save_email(page, &mut row, String::new());
        self.write(write, cx);
        cx.notify();
    }

    fn save_email(page: &mut PersonPage, row: &mut EmailRow, email: String) -> Write {
        row.committed = email.clone().into();
        row.refused = None;
        row.saving += 1;
        Write::AdditionalEmail {
            id: page.id.to_string(),
            row: row.input.entity_id().as_u64(),
            email,
            wanted: page
                .emails
                .iter()
                .map(|row| row.committed.to_string())
                .collect(),
            rows: page.email_rows.clone(),
        }
    }

    pub(super) fn email_answered(
        &mut self,
        id: &str,
        row: u64,
        rows: &Mutex<EmailRows>,
        refused: bool,
    ) {
        let mut rows = rows.lock().unwrap();
        if let Some(human) = Arc::make_mut(&mut self.data)
            .humans
            .iter_mut()
            .find(|human| human.id == id)
        {
            let emails = human
                .additional_emails
                .iter()
                .map(ToString::to_string)
                .collect();
            human.additional_emails = rows
                .show_saved(&human.email, emails)
                .into_iter()
                .map(Into::into)
                .collect();
        }
        if let Some(page) = self.person_page()
            && let Some(email) = page
                .emails
                .iter_mut()
                .find(|email| email.input.entity_id().as_u64() == row)
        {
            email.saving -= 1;
            if refused && email.saving == 0 {
                email.refused = Some(std::mem::take(&mut email.committed));
                rows.forget(row);
            }
        }
    }

    fn add_email(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = email_row(SharedString::default(), window, cx);
        focus_input(&row.input, window, cx);
        if let Some(page) = self.person_page() {
            page.new_email = Some(row);
        }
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
        let notes = page.notes.clone().unwrap_or_default();
        let name = human.avatar_name();
        let google_photo = match human.avatar {
            Some(_) => None,
            None => self.matched_photo(&human, cx),
        };
        let avatar = |size| match google_photo.clone() {
            Some(image) => avatar::picture(image, size),
            None => avatar::person(human.avatar.as_ref(), &name, size),
        };
        let (compact, large) = (avatar(24.), avatar(64.));
        let duplicates = if own_card {
            Vec::new()
        } else {
            self.data
                .duplicates(&human, &owner)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        };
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
                    .child(self.fields(colors, cx))
                    .children(self.google_details(&human, colors, cx))
                    .when(!notes.is_empty(), |view| {
                        view.child(summary(&human.summary, colors, cx))
                    })
                    .child(self.related_notes(&notes, window, colors, cx))
                    .child(div().h(px(384.))),
            )
            .into_any_element()
    }

    fn fields(&self, colors: Theme, cx: &mut Context<Self>) -> impl IntoElement {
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
            field_row(Some(crate::i18n::t_static(locale, label)), colors)
                .child(input_box(input(field)))
        };
        let human = self.data.human(&page.id).cloned().unwrap_or_default();
        let remove_email = crate::i18n::t_resolved("Remove email", cx);
        let add_email = crate::i18n::t_resolved("Add email", cx);
        div()
            .child(single(Field::Name, "Name"))
            .child(single(Field::JobTitle, "Job Title"))
            .child(
                field_row(Some(crate::i18n::t("Company", cx)), colors)
                    .child(self.company(&human, colors, cx)),
            )
            .child(single(Field::Email, "Email"))
            .children(page.emails.iter().map(|row| {
                let input = row.input.entity_id();
                field_row(None, colors).child(
                    div()
                        .flex_1()
                        .min_w(FIELD_MIN_WIDTH)
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(input_box(row.input.clone()).min_w_0())
                        .child(
                            icon_button(
                                SharedString::from(format!("remove-email-{input}")),
                                "chat/XIcon.svg",
                                14.,
                                colors,
                            )
                            .a11y_button(remove_email.text)
                            .a11y_language(remove_email.locale)
                            .size(px(24.))
                            .on_click(cx.listener(
                                move |this, event: &gpui::ClickEvent, _, cx| {
                                    if event.click_count() == 1 {
                                        this.remove_email(input, cx);
                                    }
                                },
                            )),
                        ),
                )
            }))
            .child(match &page.new_email {
                Some(row) => field_row(None, colors).child(input_box(row.input.clone())),
                None => field_row(None, colors).child(
                    div().flex_auto().min_w(FIELD_MIN_WIDTH).flex().child(
                        Button::new("add-email", ButtonVariant::Muted, &colors)
                            .debug_selector(|| "add-email".into())
                            .a11y_button(add_email.text)
                            .a11y_language(add_email.locale)
                            .ml(px(-12.))
                            .h_auto()
                            .min_h(BUTTON_HEIGHT)
                            .min_w_0()
                            .flex_shrink_1()
                            .py_1()
                            .whitespace_normal()
                            .child(div().min_w_0().child(wrapped_text(add_email.text)))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_email(window, cx)),
                            ),
                    ),
                ),
            })
            .child(single(Field::Phone, "Phone"))
            .child(single(Field::LinkedIn, "LinkedIn"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(colors.border)
                    .px_4()
                    .py_3()
                    .child(
                        text_sm(div())
                            .w(px(112.))
                            .flex_shrink_0()
                            .pt_2()
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t("Notes", cx)),
                    )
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
            .hover(move |style| style.bg(colors.accent))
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

pub(super) fn field_row(label: Option<&'static str>, colors: Theme) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .border_b_1()
        .border_color(colors.border)
        .px_4()
        .py_3()
        .child(
            text_sm(div())
                .w(px(112.))
                .flex_shrink_0()
                .text_color(colors.muted_foreground)
                .children(label),
        )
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
