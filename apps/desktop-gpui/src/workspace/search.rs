//! What shipping's open-note dialog lists (`apps/desktop/src/shared/open-note-dialog.tsx`):
//! "Go to" pages, recently opened notes and all notes, filtered by title, with the same group
//! order, separators and spacing, and cmdk's keyboard movement between the items.
//! Unlike shipping, it also lists the folders, people and organizations a query finds, between
//! the recent and all notes.

use std::sync::Arc;

use desktop_runtime::SessionId;

use super::navigation::Route;
use crate::product::navigation::{PAGES, Page, former_labels, opens_workspace};

/// Recently opened notes kept (and persisted), newest first; the dialog shows the first five.
pub const MAX_RECENT: usize = 10;
const MAX_RECENT_DISPLAY: usize = 5;
/// Like the recent notes, at most five of each kind, so the notes below stay in view.
const MAX_ENTITIES: usize = 5;

/// Shipping appends this entry to the settings navigation in its page results.
const SETTINGS: Page = Page {
    id: "settings",
    group: "Go to",
    label: "Settings",
    icon: "product/Settings02Icon.svg",
    terms: &[],
    requires_pro: false,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// A local session or a shared note.
    pub route: Route,
    pub title: Arc<str>,
    /// What its participants are found by, from `participant_words`.
    pub participants: Arc<str>,
}

/// What else the dialog finds, each opened on its own page, in its section order: the Go to
/// order of their pages, so folders, then Contacts' people and organizations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Folder,
    Person,
    Organization,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Folder, Self::Person, Self::Organization];

    fn heading(self) -> &'static str {
        match self {
            Self::Folder => "Folders",
            Self::Person => "People",
            Self::Organization => "Organizations",
        }
    }

    /// Its search analytics type, which is also its row key's prefix.
    pub fn key(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Person => "human",
            Self::Organization => "organization",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Folder => "workspace/Folder01Icon.svg",
            Self::Person => "product/UserIcon.svg",
            Self::Organization => "contacts/Building03Icon.svg",
        }
    }
}

/// A folder, person or organization.
#[derive(Clone, Debug, PartialEq)]
pub struct Entity {
    pub kind: Kind,
    pub id: Arc<str>,
    pub label: Arc<str>,
    /// Shown muted beside the label: a named person's email, a folder's parent path.
    pub hint: Arc<str>,
    /// What it is found by, from `participant_words`.
    pub words: Arc<str>,
}

impl Entity {
    /// What a screen reader reads for its row: the label and, like the row, the hint beside it,
    /// so two with the same label can be told apart.
    pub fn spoken_label(&self) -> String {
        if self.hint.is_empty() {
            self.label.to_string()
        } else {
            format!("{}, {}", self.label, self.hint)
        }
    }
}

/// The lowercase words, space-separated, that a query's words must prefix to find a note by its
/// participants' names and emails: each name word and its parts, and each email whole and by the
/// parts of its local part. "jane", "doe" and "jane.d" find jane.doe@example.com; "example" doesn't.
/// Hangul is kept as typed jamo (see `push_typed`).
pub fn participant_words(people: &str) -> Arc<str> {
    let people = people.to_lowercase();
    let mut words = String::with_capacity(people.len() * 2);
    let separator = |c: char| !c.is_alphanumeric();
    for word in people.split_whitespace() {
        push_typed(&mut words, word);
        words.push(' ');
        let local = word.split_once('@').map_or(word, |(local, _)| local);
        if local.contains(separator) {
            for part in local.split(separator).filter(|part| !part.is_empty()) {
                push_typed(&mut words, part);
                words.push(' ');
            }
        }
    }
    words.pop();
    words.into()
}

const INITIALS: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];
const VOWELS: [char; 21] = [
    'ㅏ', 'ㅐ', 'ㅑ', 'ㅒ', 'ㅓ', 'ㅔ', 'ㅕ', 'ㅖ', 'ㅗ', 'ㅘ', 'ㅙ', 'ㅚ', 'ㅛ', 'ㅜ', 'ㅝ', 'ㅞ',
    'ㅟ', 'ㅠ', 'ㅡ', 'ㅢ', 'ㅣ',
];
const FINALS: [char; 27] = [
    'ㄱ', 'ㄲ', 'ㄳ', 'ㄴ', 'ㄵ', 'ㄶ', 'ㄷ', 'ㄹ', 'ㄺ', 'ㄻ', 'ㄼ', 'ㄽ', 'ㄾ', 'ㄿ', 'ㅀ', 'ㅁ',
    'ㅂ', 'ㅄ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
];

/// Appends `text` with each Hangul syllable spelled as the jamo a two-set keyboard types for it,
/// so a syllable the input method is still composing (미, 민, 민ㅅ on the way to 민수) is part of
/// the finished name. Decomposed (conjoining) jamo are spelled the same way.
fn push_typed(out: &mut String, text: &str) {
    if text.is_ascii() {
        out.push_str(text);
        return;
    }
    for c in text.chars() {
        let code = u32::from(c) as usize;
        match code {
            0xAC00..=0xD7A3 => {
                let syllable = code - 0xAC00;
                out.push(INITIALS[syllable / 588]);
                push_jamo(out, VOWELS[syllable % 588 / 28]);
                if !syllable.is_multiple_of(28) {
                    push_jamo(out, FINALS[syllable % 28 - 1]);
                }
            }
            0x1100..=0x1112 => out.push(INITIALS[code - 0x1100]),
            0x1161..=0x1175 => push_jamo(out, VOWELS[code - 0x1161]),
            0x11A8..=0x11C2 => push_jamo(out, FINALS[code - 0x11A8]),
            _ => push_jamo(out, c),
        }
    }
}

/// Splits compound vowels and final consonant clusters into the two keys that type them.
fn push_jamo(out: &mut String, c: char) {
    let keys = match c {
        'ㄳ' => "ㄱㅅ",
        'ㄵ' => "ㄴㅈ",
        'ㄶ' => "ㄴㅎ",
        'ㄺ' => "ㄹㄱ",
        'ㄻ' => "ㄹㅁ",
        'ㄼ' => "ㄹㅂ",
        'ㄽ' => "ㄹㅅ",
        'ㄾ' => "ㄹㅌ",
        'ㄿ' => "ㄹㅍ",
        'ㅀ' => "ㄹㅎ",
        'ㅄ' => "ㅂㅅ",
        'ㅘ' => "ㅗㅏ",
        'ㅙ' => "ㅗㅐ",
        'ㅚ' => "ㅗㅣ",
        'ㅝ' => "ㅜㅓ",
        'ㅞ' => "ㅜㅔ",
        'ㅟ' => "ㅜㅣ",
        'ㅢ' => "ㅡㅣ",
        _ => {
            out.push(c);
            return;
        }
    };
    out.push_str(keys);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// A group heading, with the separator line above it when another group precedes it.
    Heading {
        label: &'static str,
        separator: bool,
    },
    Page(Page),
    Note {
        note: Note,
        recent: bool,
    },
    Entity(Entity),
    /// The `pb-1.5` closing a group that another group follows.
    Gap,
}

impl Row {
    pub fn selectable(&self) -> bool {
        matches!(self, Self::Page(_) | Self::Note { .. } | Self::Entity(_))
    }

    /// cmdk's item value, so a selection survives a reload of the same results.
    pub fn key(&self) -> Option<String> {
        Some(match self {
            Self::Page(page) => format!("page-{}", page.id),
            Self::Note { note, recent } => match &note.route {
                Route::Session(id) if *recent => format!("recent-{}", id.0),
                Route::Session(id) => format!("session-{}", id.0),
                Route::SharedSession(id) => format!("shared_session-{id}"),
                _ => return None,
            },
            Self::Entity(entity) => format!("{}-{}", entity.kind.key(), entity.id),
            Self::Heading { .. } | Self::Gap => return None,
        })
    }

    /// Where choosing the row goes, and whether it opens in a new tab: pages open a new tab,
    /// notes and the other entities replace the current one.
    pub fn destination(&self) -> Option<(Route, bool)> {
        match self {
            Self::Page(page) => Some((page_route(*page), true)),
            Self::Note { note, .. } => Some((note.route.clone(), false)),
            Self::Entity(entity) => {
                let id = entity.id.clone();
                let route = match entity.kind {
                    Kind::Folder => Route::Folder(id),
                    Kind::Person => Route::Human(id),
                    Kind::Organization => Route::Organization(id),
                };
                Some((route, false))
            }
            Self::Heading { .. } | Self::Gap => None,
        }
    }
}

/// Settings pages carry a "Settings" hint; pages that open a workspace view do not.
pub fn hint(page: Page) -> Option<&'static str> {
    (page.id != SETTINGS.id && !opens_workspace(page)).then_some("Settings")
}

fn page_route(page: Page) -> Route {
    match page.id {
        "settings" => Route::Settings("app".into()),
        "folders" => Route::Folders,
        "calendar" => Route::Calendar,
        "contacts" => Route::Contacts,
        "templates" => Route::Templates,
        "automations" => Route::Automations,
        "changelog" => Route::Changelog,
        id => Route::Settings(id.into()),
    }
}

/// The dialog's rows for `query` in a library without contacts. `notes` are newest first;
/// `recent` is newest first.
#[cfg(test)]
pub fn rows(notes: &[Note], recent: &[SessionId], query: &str) -> Vec<Row> {
    rows_for_locale(notes, &[], recent, query, crate::i18n::SOURCE_LOCALE)
}

/// `entities` are in the order their sections list them.
pub fn rows_for_locale(
    notes: &[Note],
    entities: &[Entity],
    recent: &[SessionId],
    query: &str,
    locale: &str,
) -> Vec<Row> {
    let locale = crate::i18n::resolve_display_locale(locale);
    let trimmed = query.trim().to_lowercase();
    let empty = trimmed.is_empty();
    let pages = PAGES
        .iter()
        .copied()
        .chain([SETTINGS])
        .filter(|page| {
            if empty {
                page.id == SETTINGS.id || opens_workspace(*page)
            } else {
                [Some(page.label), Some(page.group), hint(*page)]
                    .into_iter()
                    .flatten()
                    .chain(former_labels(*page).iter().copied())
                    .any(|text| {
                        text.to_lowercase().contains(&trimmed)
                            || crate::i18n::t_static(locale, text)
                                .to_lowercase()
                                .contains(&trimmed)
                    })
            }
        })
        .collect::<Vec<_>>();
    // Shipping matches note titles against the untrimmed query.
    let lower = query.to_lowercase();
    // Hangul matches anywhere in a name, since Korean names have no space before the given name.
    let query_words = lower
        .split_whitespace()
        .map(|word| {
            let mut typed = String::new();
            push_typed(&mut typed, word);
            let hangul = typed.chars().any(|c| ('ㄱ'..='ㅣ').contains(&c));
            (typed, hangul)
        })
        .collect::<Vec<_>>();
    let words_match = |words: &str| {
        query_words.iter().all(|(query, hangul)| {
            words.split(' ').any(|word| {
                word.starts_with(query.as_str())
                    || (*hangul
                        && word
                            .split_once('@')
                            .map_or(word, |(local, _)| local)
                            .contains(query.as_str()))
            })
        })
    };
    let untitled = crate::i18n::t_static(locale, "Untitled").to_lowercase();
    let matches = |note: &&Note| {
        empty
            || if note.title.is_empty() {
                untitled.contains(&lower) || "untitled".contains(&lower)
            } else {
                note.title.to_lowercase().contains(&lower)
            }
            || words_match(&note.participants)
    };
    let recent = recent
        .iter()
        .take(MAX_RECENT_DISPLAY)
        .filter_map(|id| {
            let route = Route::Session(id.clone());
            notes.iter().find(|note| note.route == route)
        })
        .collect::<Vec<_>>();
    let others = notes
        .iter()
        .filter(|note| !recent.iter().any(|recent| recent.route == note.route))
        .filter(matches)
        .collect::<Vec<_>>();
    let recent = recent.into_iter().filter(matches).collect::<Vec<_>>();
    let entities = Kind::ALL.map(|kind| {
        entities
            .iter()
            .filter(|entity| !empty && entity.kind == kind && words_match(&entity.words))
            .take(MAX_ENTITIES)
            .map(|entity| Row::Entity(entity.clone()))
            .collect::<Vec<_>>()
    });
    let go_to = || pages.iter().copied().map(Row::Page).collect::<Vec<_>>();
    let note_rows = |notes: Vec<&Note>, recent: bool| {
        notes
            .into_iter()
            .map(|note| Row::Note {
                note: note.clone(),
                recent,
            })
            .collect::<Vec<_>>()
    };

    // Each group after the first is closed by a gap and opened under a separator.
    let mut rows = Vec::new();
    let mut group = |label: &'static str, items: Vec<Row>| {
        if items.is_empty() {
            return;
        }
        let separator = !rows.is_empty();
        if separator {
            rows.push(Row::Gap);
        }
        rows.push(Row::Heading { label, separator });
        rows.extend(items);
    };
    if !empty {
        group("Go to", go_to());
    }
    group("Recent", note_rows(recent, true));
    if empty {
        group("Go to", go_to());
    }
    for (kind, items) in Kind::ALL.into_iter().zip(entities) {
        group(kind.heading(), items);
    }
    group("All Notes", note_rows(others, false));
    rows
}

#[derive(Clone, Copy, Debug)]
pub enum Move {
    Next,
    Previous,
    First,
    Last,
    /// Alt+arrow: the first item of the next or previous group.
    NextGroup,
    PreviousGroup,
}

/// cmdk's selection movement: no wrapping, and group jumps fall back to a single step.
pub fn step(rows: &[Row], selected: Option<usize>, movement: Move) -> Option<usize> {
    let items = (0..rows.len())
        .filter(|&index| rows[index].selectable())
        .collect::<Vec<_>>();
    let position = selected.and_then(|selected| items.iter().position(|&index| index == selected));
    let by = |offset: isize| {
        let target = position.map_or(offset - 1, |position| position as isize + offset);
        usize::try_from(target)
            .ok()
            .and_then(|target| items.get(target).copied())
            .or(selected)
    };
    let heading = |index: usize| {
        (0..=index)
            .rev()
            .find(|&row| matches!(rows[row], Row::Heading { .. }))
    };
    let first_after = |row: usize| items.iter().copied().find(|&item| item > row);
    match movement {
        Move::Next => by(1),
        Move::Previous => by(-1),
        Move::First => items.first().copied().or(selected),
        Move::Last => items.last().copied().or(selected),
        Move::NextGroup => selected
            .and_then(|selected| {
                (selected..rows.len()).find(|&row| matches!(rows[row], Row::Heading { .. }))
            })
            .and_then(first_after)
            .or_else(|| by(1)),
        Move::PreviousGroup => selected
            .and_then(heading)
            .and_then(|current| current.checked_sub(1))
            .and_then(heading)
            .and_then(first_after)
            .or_else(|| by(-1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str, title: &str) -> Note {
        Note {
            route: Route::Session(SessionId(id.into())),
            title: title.into(),
            participants: "".into(),
        }
    }

    fn library() -> Vec<Note> {
        vec![
            note("a", "Weekly product sync"),
            Note {
                route: Route::SharedSession("share".into()),
                title: "Shared roadmap".into(),
                participants: "".into(),
            },
            note("b", "Customer call"),
            note("c", "Hiring debrief"),
        ]
    }

    fn outline(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Heading { label, separator } => {
                    format!("{}{label}", if *separator { "--" } else { "" })
                }
                Row::Page(page) => format!("page:{}", page.id),
                Row::Note { note, .. } => format!("{}", note.title),
                Row::Entity(entity) => format!("{:?}:{}", entity.kind, entity.id).to_lowercase(),
                Row::Gap => "gap".into(),
            })
            .collect()
    }

    #[test]
    fn empty_query_lists_recent_then_top_level_pages_then_the_remaining_notes() {
        let rows = rows(
            &library(),
            &[SessionId("c".into()), SessionId("gone".into())],
            "",
        );
        assert_eq!(
            outline(&rows),
            [
                "Recent",
                "Hiring debrief",
                "gap",
                "--Go to",
                "page:folders",
                "page:calendar",
                "page:contacts",
                "page:templates",
                "page:automations",
                "page:settings",
                "gap",
                "--All Notes",
                "Weekly product sync",
                "Shared roadmap",
                "Customer call",
            ]
        );
        assert_eq!(rows[1].key().unwrap(), "recent-c");
        assert_eq!(
            rows[4].destination(),
            Some((Route::Folders, true)),
            "pages open a new tab"
        );
        assert_eq!(
            rows[12].destination(),
            Some((Route::Session(SessionId("a".into())), false))
        );
    }

    #[test]
    fn merged_settings_pages_are_found_by_their_former_labels() {
        for (query, page) in [
            ("appearance", "app"),
            ("Billing", "plan"),
            ("account and billing", "profile"),
            ("account and billing", "plan"),
            ("permissions", "privacy"),
            ("notes and sync", "sync"),
            ("developers", "developers"),
            ("transcription", "transcription"),
            ("voice", "transcription"),
            ("dictionary", "transcription"),
            ("Intelligence", "intelligence"),
            ("summaries and chat", "intelligence"),
        ] {
            let found = rows(&library(), &[], query);
            assert!(
                found
                    .iter()
                    .any(|row| row.destination() == Some((Route::Settings(page.into()), true))),
                "{query} should open {page}"
            );
        }
    }

    #[test]
    fn query_matches_page_labels_groups_and_hints_before_notes_by_title() {
        let recent = [SessionId("a".into())];
        assert_eq!(
            outline(&rows(&library(), &recent, "SYNC")),
            [
                "Go to",
                "page:sync",
                "gap",
                "--Recent",
                "Weekly product sync"
            ]
        );
        // Pages match the trimmed query; notes match it untrimmed, like shipping.
        assert_eq!(
            outline(&rows(&library(), &recent, " sync ")),
            ["Go to", "page:sync"]
        );
        assert_eq!(
            outline(&rows(&library(), &recent, "roadmap")),
            ["All Notes", "Shared roadmap"]
        );
        let settings = rows(&library(), &[], "settings");
        assert_eq!(settings.iter().filter(|row| row.selectable()).count(), 19);
        assert_eq!(
            settings[1].destination(),
            Some((Route::Settings("app".into()), true))
        );
        assert_eq!(
            rows(&library(), &[], "release notes")[1].destination(),
            Some((Route::Changelog, true))
        );
        assert!(rows(&library(), &recent, "nothing like this").is_empty());
    }

    /// Cmd-K matched titles only, so part of a participant's name or email listed nothing.
    #[test]
    fn notes_are_found_by_a_word_prefix_of_a_participant_name_or_email_local_part() {
        let notes = [
            Note {
                participants: participant_words("danak.whitfield@example.com"),
                ..note("email", "Weekly product sync")
            },
            Note {
                participants: participant_words("Priya Raman-Lowe priya@example.org"),
                ..note("named", "Customer call")
            },
            note("other", "Hiring debrief"),
        ];
        let titles = |query: &str| {
            rows(&notes, &[], query)
                .iter()
                .filter_map(|row| match row {
                    Row::Note { note, .. } => Some(note.title.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for query in ["dana", "Whit", "danak.whitfield@ex"] {
            assert_eq!(titles(query), ["Weekly product sync"], "{query}");
        }
        for query in ["priya", "Priya R", "lowe", "raman-l"] {
            assert_eq!(titles(query), ["Customer call"], "{query}");
        }
        for query in ["ana", "example", "dana priya"] {
            assert!(titles(query).is_empty(), "{query}");
        }
    }

    fn entity(kind: Kind, id: &str, label: &str, hint: &str) -> Entity {
        Entity {
            kind,
            id: id.into(),
            label: label.into(),
            hint: hint.into(),
            words: participant_words(&format!("{label} {hint}")),
        }
    }

    fn person(id: &str, name: &str, email: &str) -> Entity {
        if name.is_empty() {
            entity(Kind::Person, id, email, "")
        } else {
            entity(Kind::Person, id, name, email)
        }
    }

    /// Cmd-K listed no contacts, so a person's page could only be opened from Contacts.
    #[test]
    fn people_found_by_a_word_prefix_are_listed_between_recent_and_all_notes() {
        let people = [
            person("dana", "Dana Whitfield", "dana.w@example.com"),
            person("priya", "Priya Raman-Lowe", ""),
            person("mail", "", "danak@example.org"),
        ];
        let notes = [
            Note {
                participants: participant_words("Dana Whitfield"),
                ..note("a", "Weekly product sync")
            },
            note("b", "Customer call"),
            Note {
                participants: participant_words("Dana Whitfield"),
                ..note("c", "Hiring debrief")
            },
        ];
        let recent = [SessionId("c".into())];
        let rows = |query: &str| {
            rows_for_locale(&notes, &people, &recent, query, crate::i18n::SOURCE_LOCALE)
        };
        assert_eq!(
            outline(&rows("dana")),
            [
                "Recent",
                "Hiring debrief",
                "gap",
                "--People",
                "person:dana",
                "person:mail",
                "gap",
                "--All Notes",
                "Weekly product sync",
            ]
        );
        let lowe = rows("lowe");
        assert_eq!(outline(&lowe), ["People", "person:priya"]);
        assert_eq!(lowe[1].key().unwrap(), "human-priya");
        assert_eq!(
            lowe[1].destination(),
            Some((Route::Human("priya".into()), false)),
            "people replace the current tab, like notes"
        );
        for query in ["", "ana", "example", "dana priya"] {
            assert!(
                !rows(query).iter().any(|row| matches!(row, Row::Entity(_))),
                "{query:?}"
            );
        }
        let many = (0..7)
            .map(|index| person(&format!("sam{index}"), &format!("Sam Ortiz {index}"), ""))
            .collect::<Vec<_>>();
        assert_eq!(
            outline(&rows_for_locale(
                &[],
                &many,
                &[],
                "sam",
                crate::i18n::SOURCE_LOCALE
            )),
            [
                "People",
                "person:sam0",
                "person:sam1",
                "person:sam2",
                "person:sam3",
                "person:sam4"
            ]
        );
        assert_ne!(
            person("a", "Sam Ortiz", "sam@example.com").spoken_label(),
            person("b", "Sam Ortiz", "sam.ortiz@example.org").spoken_label(),
            "a screen reader tells same-named people apart"
        );
        assert_eq!(
            outline(&rows_for_locale(
                &[],
                &[person("kim", "김민수", "")],
                &[],
                "민수",
                crate::i18n::SOURCE_LOCALE
            )),
            ["People", "person:kim"],
            "people share the participants' Hangul matching"
        );
    }

    /// Korean names are written without a space, so prefix matching missed a given name inside
    /// one, and a syllable still being composed matched nothing until it was finished.
    #[test]
    fn hangul_queries_match_inside_a_participant_name_while_latin_stays_prefix_only() {
        let notes = [
            Note {
                participants: participant_words("김민수 minsu@example.com"),
                ..note("kim", "Weekly product sync")
            },
            Note {
                participants: participant_words("정왕범 wb@회사.한국"),
                ..note("jung", "Customer call")
            },
            Note {
                participants: participant_words("Dana Whitfield"),
                ..note("dana", "Hiring debrief")
            },
            Note {
                // 한지우 decomposed, as some macOS sources store it.
                participants: participant_words(
                    "\u{1112}\u{1161}\u{11ab}\u{110c}\u{1175}\u{110b}\u{116e}",
                ),
                ..note("han", "Design review")
            },
        ];
        let titles = |query: &str| {
            rows(&notes, &[], query)
                .iter()
                .filter_map(|row| match row {
                    Row::Note { note, .. } => Some(note.title.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for query in [
            "민수",
            "김민",
            "미",
            "민",
            "민ㅅ",
            "\u{1106}\u{1175}\u{11ab}",
        ] {
            assert_eq!(titles(query), ["Weekly product sync"], "{query}");
        }
        for query in ["왕", "오", "와", "wb@회", "wb@회사.한국"] {
            assert_eq!(titles(query), ["Customer call"], "{query}");
        }
        assert_eq!(titles("지우"), ["Design review"]);
        for query in ["수민", "ana", "itfield", "회사", "한국"] {
            assert!(titles(query).is_empty(), "{query}");
        }
    }

    /// Cmd-K listed no folders or organizations, so their pages could only be opened from the
    /// sidebar and Contacts.
    #[test]
    fn folders_and_organizations_found_by_a_word_start_get_sections_that_open_their_pages() {
        let entities = [
            entity(Kind::Folder, "f-acme", "Acme", "Clients"),
            entity(Kind::Folder, "f-plans", "기획", "Projects"),
            person("p-acme", "Acme Bot", "bot@example.com"),
            entity(Kind::Organization, "o-acme", "Acme Corp", ""),
            entity(Kind::Organization, "o-kr", "한빛상사", ""),
        ];
        let rows =
            |query: &str| rows_for_locale(&[], &entities, &[], query, crate::i18n::SOURCE_LOCALE);
        let acme = rows("acme");
        assert_eq!(
            outline(&acme),
            [
                "Folders",
                "folder:f-acme",
                "gap",
                "--People",
                "person:p-acme",
                "gap",
                "--Organizations",
                "organization:o-acme",
            ]
        );
        assert_eq!(acme[1].key().unwrap(), "folder-f-acme");
        assert_eq!(
            acme[1].destination(),
            Some((Route::Folder("f-acme".into()), false))
        );
        assert_eq!(acme[7].key().unwrap(), "organization-o-acme");
        assert_eq!(
            acme[7].destination(),
            Some((Route::Organization("o-acme".into()), false))
        );
        assert_eq!(outline(&rows("clients")), ["Folders", "folder:f-acme"]);
        assert_eq!(outline(&rows("획")), ["Folders", "folder:f-plans"]);
        assert_eq!(outline(&rows("빛")), ["Organizations", "organization:o-kr"]);
        for query in ["", "cme", "corp acme bot"] {
            assert!(
                !rows(query).iter().any(|row| matches!(row, Row::Entity(_))),
                "{query:?}"
            );
        }
        assert_eq!(entities[0].spoken_label(), "Acme, Clients");
        let folders = (0..7)
            .map(|index| {
                entity(
                    Kind::Folder,
                    &format!("f{index}"),
                    &format!("Sprint {index}"),
                    "",
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            outline(&rows_for_locale(
                &[],
                &folders,
                &[],
                "sprint",
                crate::i18n::SOURCE_LOCALE
            )),
            [
                "Folders",
                "folder:f0",
                "folder:f1",
                "folder:f2",
                "folder:f3",
                "folder:f4"
            ]
        );
    }

    #[test]
    fn keyboard_moves_like_cmdk_without_wrapping() {
        let rows = rows(&library(), &[SessionId("c".into())], "");
        let first = step(&rows, None, Move::Next);
        assert_eq!(first, Some(1));
        assert_eq!(step(&rows, first, Move::Previous), first);
        assert_eq!(step(&rows, first, Move::Next), Some(4));
        assert_eq!(step(&rows, Some(4), Move::NextGroup), Some(12));
        assert_eq!(step(&rows, Some(12), Move::PreviousGroup), Some(4));
        assert_eq!(step(&rows, Some(4), Move::PreviousGroup), Some(1));
        assert_eq!(step(&rows, Some(14), Move::NextGroup), Some(14));
        assert_eq!(step(&rows, Some(4), Move::Last), Some(14));
        assert_eq!(step(&rows, Some(14), Move::Next), Some(14));
        assert_eq!(step(&rows, Some(14), Move::First), Some(1));
    }

    #[test]
    fn rows_for_locale_matches_translated_page_labels() {
        assert_eq!(
            outline(&rows_for_locale(&[], &[], &[], "회의", "ko")),
            ["Go to", "page:meetings"]
        );
        assert_eq!(
            outline(&rows_for_locale(&[], &[], &[], "알림", "ko")),
            ["Go to", "page:notifications"]
        );
        assert!(
            outline(&rows_for_locale(&[], &[], &[], "설정", "ko"))
                .iter()
                .any(|entry| entry == "page:settings")
        );
        assert!(
            outline(&rows_for_locale(&[], &[], &[], "Ajustes", "es"))
                .iter()
                .any(|entry| entry == "page:settings")
        );
    }
}
