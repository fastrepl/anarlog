use std::{collections::VecDeque, sync::Arc};

use desktop_runtime::SessionId;

pub const MAX_HISTORY: usize = 100;
pub const MAX_CLOSED: usize = 10;
pub(crate) const NOTE_SURFACE_MIN_WIDTH: f32 = 500.;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Route {
    Session(SessionId),
    SharedSession(Arc<str>),
    SharedPreview(Arc<str>),
    Contacts,
    Templates,
    Automations,
    Folders,
    Folder(Arc<str>),
    Human(Arc<str>),
    Organization(Arc<str>),
    Home,
    Calendar,
    Changelog,
    Settings(Arc<str>),
    Onboarding,
    Edit(Arc<str>),
    Task(Arc<str>),
    DailySummary(Arc<str>),
}

impl Route {
    pub fn settings(section: &str) -> Self {
        match section {
            "calendar" => Self::Calendar,
            "automations" => Self::Automations,
            "folders" => Self::Folders,
            "audio" => Self::Settings("meetings".into()),
            "keyboard" | "hotkeys" => Self::Settings("shortcuts".into()),
            "ai" | "voice" | "dictionary" | "personalization" => {
                Self::Settings("transcription".into())
            }
            "data" => Self::Settings("imports".into()),
            "account" | "billing" | "profile" | "plan" | "stats" | "insights" | "app"
            | "meetings" | "appearance" | "sync" | "team" | "notifications" | "imports"
            | "developers" | "privacy" | "permissions" | "transcription" | "intelligence"
            | "dictation" | "shortcuts" | "todo" | "referrals" | "crm" => {
                Self::Settings(section.into())
            }
            _ => Self::Settings("app".into()),
        }
    }

    pub fn same_resource(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Settings(_), Self::Settings(_)))
            || (self.contacts() && other.contacts())
            || self == other
    }

    pub fn contacts(&self) -> bool {
        matches!(
            self,
            Self::Contacts | Self::Human(_) | Self::Organization(_)
        )
    }

    pub fn custom_sidebar(&self) -> bool {
        matches!(
            self,
            Self::Contacts
                | Self::Human(_)
                | Self::Organization(_)
                | Self::Templates
                | Self::Automations
                | Self::Folders
                | Self::Calendar
                | Self::Settings(_)
        )
    }

    pub fn note(&self) -> bool {
        matches!(
            self,
            Self::Session(_) | Self::SharedSession(_) | Self::SharedPreview(_)
        )
    }

    pub fn pinnable(&self) -> bool {
        !matches!(self, Self::SharedSession(_) | Self::SharedPreview(_))
    }

    pub fn persistent_pin(&self) -> bool {
        self.pinnable() && !matches!(self, Self::Home | Self::Task(_) | Self::DailySummary(_))
    }

    fn historic(&self) -> bool {
        !matches!(self, Self::Home | Self::SharedPreview(_))
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Session(_) => "Note",
            Self::SharedSession(_) => "Shared note",
            Self::SharedPreview(_) => "Shared preview",
            Self::Contacts | Self::Human(_) | Self::Organization(_) => "Contacts",
            Self::Templates => "Templates",
            Self::Automations => "Automations",
            Self::Folders => "Folders",
            Self::Folder(_) => "Folder",
            Self::Home => "Home",
            Self::Calendar => "Calendar",
            Self::Changelog => "What's new",
            Self::Settings(_) => "Settings",
            Self::Onboarding => "Welcome",
            Self::Edit(_) => "Edit",
            Self::Task(_) => "Task",
            Self::DailySummary(_) => "Daily summary",
        }
    }

    pub fn localized_label(&self, cx: &gpui::App) -> crate::i18n::LocalizedText {
        match self {
            Self::Session(_) => {
                let resolved = crate::i18n::t_resolved("note", cx);
                if resolved.locale == crate::i18n::SOURCE_LOCALE {
                    crate::i18n::t_resolved("Note", cx)
                } else {
                    resolved
                }
            }
            Self::SharedSession(_)
            | Self::Contacts
            | Self::Human(_)
            | Self::Organization(_)
            | Self::Templates
            | Self::Automations
            | Self::Folders
            | Self::Folder(_)
            | Self::Calendar
            | Self::Settings(_)
            | Self::Home
            | Self::SharedPreview(_)
            | Self::Changelog
            | Self::Onboarding
            | Self::Task(_)
            | Self::DailySummary(_) => crate::i18n::t_resolved(self.label(), cx),
            Self::Edit(_) => crate::i18n::t_resolved("Edit page title", cx),
        }
    }

    pub fn analytics_view(&self) -> Option<&'static str> {
        Some(match self {
            Self::Session(_) => "sessions",
            Self::SharedSession(_) | Self::SharedPreview(_) => "shared_sessions",
            Self::Contacts | Self::Human(_) | Self::Organization(_) => "contacts",
            Self::Templates => "templates",
            Self::Automations => "automations",
            Self::Folders | Self::Folder(_) => "folders",
            Self::Calendar => "calendar",
            Self::Changelog => "changelog",
            Self::Settings(_) => "settings",
            Self::Onboarding => "onboarding",
            Self::DailySummary(_) => "daily_summary",
            Self::Home => "empty",
            Self::Edit(_) | Self::Task(_) => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SlotId(pub u64);

#[derive(Clone, Debug)]
pub struct Tab {
    pub slot: SlotId,
    pub route: Route,
    pub pinned: bool,
    pub return_to: Option<(SlotId, Route)>,
    history: VecDeque<Route>,
    cursor: usize,
}

impl Tab {
    fn push(&mut self, route: Route) {
        self.route = route.clone();
        if !route.historic() {
            return;
        }
        self.history.truncate(self.cursor + 1);
        self.history.push_back(route);
        if self.history.len() > MAX_HISTORY {
            self.history.pop_front();
        }
        self.cursor = self.history.len().saturating_sub(1);
    }

    pub fn can_back(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_forward(&self) -> bool {
        self.cursor + 1 < self.history.len()
    }
}

#[derive(Default)]
pub struct Navigation {
    pub tabs: Vec<Tab>,
    pub active: Option<SlotId>,
    closed: VecDeque<Route>,
    next_slot: u64,
}

impl Navigation {
    #[cfg(test)]
    pub fn visited(&self) -> Vec<Route> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.history.iter().cloned())
            .collect()
    }

    pub fn current(&self) -> Option<&Tab> {
        self.tabs.iter().find(|tab| Some(tab.slot) == self.active)
    }

    pub fn open(&mut self, route: Route, new_slot: bool, protect_current: bool) -> SlotId {
        let origin = self.current().and_then(|tab| {
            (route.custom_sidebar() && !tab.route.same_resource(&route))
                .then(|| (tab.slot, tab.route.clone()))
        });
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.route.same_resource(&route))
        {
            if origin.is_some() || self.active != Some(tab.slot) {
                tab.return_to = origin;
            }
            tab.route = route.clone();
            if let Some(current) = tab.history.get_mut(tab.cursor) {
                *current = route;
            }
            self.active = Some(tab.slot);
            return tab.slot;
        }
        let replace =
            !new_slot && !protect_current && self.current().is_some_and(|tab| !tab.pinned);
        if replace {
            let slot = self.active.expect("current tab exists");
            self.clear_origins(slot);
            let tab = self.tabs.iter_mut().find(|tab| tab.slot == slot).unwrap();
            tab.return_to = origin;
            tab.push(route);
            return slot;
        }
        self.next_slot = self.next_slot.checked_add(1).expect("slot ids exhausted");
        let slot = SlotId(self.next_slot);
        let mut tab = Tab {
            slot,
            route: route.clone(),
            pinned: false,
            return_to: origin,
            history: VecDeque::new(),
            cursor: 0,
        };
        tab.push(route);
        self.tabs.push(tab);
        self.active = Some(slot);
        slot
    }

    pub fn select(&mut self, slot: SlotId) -> bool {
        if self.tabs.iter().any(|tab| tab.slot == slot) {
            self.active = Some(slot);
            true
        } else {
            false
        }
    }

    pub fn history_target(&self, forward: bool) -> Option<Route> {
        let tab = self.current()?;
        let index = if forward {
            tab.cursor.checked_add(1)?
        } else {
            tab.cursor.checked_sub(1)?
        };
        tab.history.get(index).cloned()
    }

    pub fn travel(&mut self, forward: bool) -> bool {
        let Some(route) = self.history_target(forward) else {
            return false;
        };
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| Some(tab.slot) == self.active)
            .unwrap();
        if forward {
            tab.cursor += 1;
        } else {
            tab.cursor -= 1;
        }
        tab.route = route;
        true
    }

    pub fn close(&mut self, slot: SlotId) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.slot == slot) else {
            return false;
        };
        let tab = self.tabs.remove(index);
        if !matches!(tab.route, Route::SharedPreview(_)) {
            self.closed.push_back(tab.route);
            if self.closed.len() > MAX_CLOSED {
                self.closed.pop_front();
            }
        }
        self.clear_origins(slot);
        if self.active == Some(slot) {
            self.active = self
                .tabs
                .get(index.min(self.tabs.len().saturating_sub(1)))
                .map(|tab| tab.slot);
        }
        true
    }

    pub fn remove_sessions(&mut self, ids: &[SessionId]) {
        let slots = self
            .tabs
            .iter()
            .filter_map(|tab| {
                matches!(&tab.route, Route::Session(id) if ids.contains(id)).then_some(tab.slot)
            })
            .collect::<Vec<_>>();
        for slot in slots {
            self.close(slot);
        }
        for id in ids {
            self.invalidate(&Route::Session(id.clone()));
        }
        if self.tabs.is_empty() {
            self.open(Route::Home, true, false);
        }
    }

    pub fn restore_target(&self) -> Option<Route> {
        self.closed.back().cloned()
    }

    pub fn restore(&mut self) -> Option<SlotId> {
        let route = self.closed.pop_back()?;
        Some(self.open(route, true, false))
    }

    pub fn pin(&mut self, slot: SlotId, pinned: bool) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.slot == slot) else {
            return false;
        };
        if !self.tabs[index].route.pinnable() || self.tabs[index].pinned == pinned {
            return false;
        }
        let mut tab = self.tabs.remove(index);
        tab.pinned = pinned;
        let boundary = self.tabs.iter().filter(|tab| tab.pinned).count();
        self.tabs.insert(boundary, tab);
        true
    }

    pub fn reorder(&mut self, slot: SlotId, at: SlotId) -> bool {
        let Some(from) = self.tabs.iter().position(|tab| tab.slot == slot) else {
            return false;
        };
        let Some(to) = self.tabs.iter().position(|tab| tab.slot == at) else {
            return false;
        };
        if self.tabs[from].pinned != self.tabs[to].pinned {
            return false;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        true
    }

    pub fn invalidate(&mut self, resource: &Route) {
        for tab in &mut self.tabs {
            let before = tab
                .history
                .iter()
                .take(tab.cursor)
                .filter(|route| route.same_resource(resource))
                .count();
            tab.history.retain(|route| !route.same_resource(resource));
            tab.cursor = tab
                .cursor
                .saturating_sub(before)
                .min(tab.history.len().saturating_sub(1));
            if tab.route.same_resource(resource) {
                tab.route = if matches!(resource, Route::Session(_)) {
                    Route::Home
                } else {
                    tab.history.get(tab.cursor).cloned().unwrap_or(Route::Home)
                };
                tab.pinned = false;
            }
            if tab
                .return_to
                .as_ref()
                .is_some_and(|(_, route)| route.same_resource(resource))
            {
                tab.return_to = None;
            }
        }
        self.tabs.sort_by_key(|tab| !tab.pinned);
        self.closed.retain(|route| !route.same_resource(resource));
    }

    fn clear_origins(&mut self, slot: SlotId) {
        for tab in &mut self.tabs {
            if tab
                .return_to
                .as_ref()
                .is_some_and(|(origin, _)| *origin == slot)
            {
                tab.return_to = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str) -> Route {
        Route::Session(SessionId(id.into()))
    }

    #[gpui::test]
    fn edit_page_tab_keeps_its_english_label_under_its_own_msgid(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let label = Route::Edit("edit".into()).localized_label(cx);
            assert_eq!(label.text, "Edit");
        });
    }

    #[test]
    fn resource_identity_is_independent_of_slot_history() {
        let mut nav = Navigation::default();
        let first = nav.open(note("a"), true, false);
        nav.open(note("b"), false, false);
        assert_eq!(nav.current().unwrap().slot, first);
        let second = nav.open(note("c"), true, false);
        nav.open(note("d"), false, false);
        nav.select(first);
        assert!(nav.travel(false));
        assert_eq!(nav.current().unwrap().route, note("a"));
        nav.select(second);
        assert!(nav.travel(false));
        assert_eq!(nav.current().unwrap().route, note("c"));
        assert_eq!(nav.open(note("a"), true, false), first);
        assert_eq!(nav.tabs.len(), 2);
    }

    #[test]
    fn histories_and_closed_restore_are_bounded() {
        let mut nav = Navigation::default();
        let first = nav.open(note("0"), true, false);
        for index in 1..150 {
            nav.open(note(&index.to_string()), false, false);
        }
        assert_eq!(nav.current().unwrap().history.len(), MAX_HISTORY);
        nav.travel(false);
        nav.open(note("replacement"), false, false);
        assert!(!nav.current().unwrap().can_forward());
        nav.close(first);
        let restored = nav.restore().unwrap();
        assert_ne!(first, restored);
        assert_eq!(nav.current().unwrap().route, note("replacement"));
        for index in 0..30 {
            let slot = nav.open(note(&format!("closed-{index}")), true, false);
            nav.close(slot);
        }
        assert_eq!(nav.closed.len(), MAX_CLOSED);
        nav.restore();
        assert_eq!(nav.current().unwrap().route, note("closed-29"));
    }

    #[test]
    fn previews_never_enter_history_restore_or_pins() {
        let mut nav = Navigation::default();
        let slot = nav.open(note("a"), true, false);
        nav.open(Route::SharedPreview("preview".into()), false, false);
        assert_eq!(nav.current().unwrap().history.len(), 1);
        assert!(!nav.pin(slot, true));
        nav.close(slot);
        assert!(nav.restore().is_none());
        let shared = nav.open(Route::SharedSession("a".into()), true, false);
        assert!(!nav.pin(shared, true));
        assert!(!note("a").same_resource(&Route::SharedSession("a".into())));
    }

    #[test]
    fn pinned_and_recording_slots_are_not_replaced() {
        let mut nav = Navigation::default();
        let a = nav.open(note("a"), false, false);
        nav.pin(a, true);
        assert_ne!(nav.open(note("b"), false, false), a);
        let b = nav.active.unwrap();
        assert_ne!(nav.open(note("c"), false, true), b);
    }

    #[test]
    fn invalidation_and_reordering_keep_pin_groups_and_active_slot_stable() {
        let mut nav = Navigation::default();
        let a = nav.open(note("a"), true, false);
        let b = nav.open(note("b"), true, false);
        let c = nav.open(note("c"), true, false);
        nav.pin(a, true);
        nav.pin(b, true);
        assert!(!nav.reorder(c, a));
        assert!(nav.reorder(a, b));
        assert_eq!(
            nav.tabs.iter().map(|tab| tab.slot).collect::<Vec<_>>(),
            vec![b, a, c]
        );
        assert_eq!(nav.active, Some(c));
        nav.select(b);
        nav.invalidate(&note("b"));
        assert_eq!(nav.tabs[0].slot, a);
        assert!(nav.tabs[0].pinned);
        assert!(nav.tabs[1..].iter().all(|tab| !tab.pinned));
        assert_eq!(nav.active, Some(b));
        assert_eq!(nav.current().unwrap().route, Route::Home);
    }

    #[test]
    fn deleting_active_sessions_selects_survivor_and_purges_navigation_history() {
        let mut nav = Navigation::default();
        let surviving = nav.open(note("deleted"), true, false);
        nav.open(note("survivor"), false, false);
        let removed = nav.open(note("deleted"), true, false);
        nav.pin(removed, true);
        nav.remove_sessions(&[SessionId("deleted".into())]);
        assert_eq!(nav.active, Some(surviving));
        assert_eq!(nav.current().unwrap().route, note("survivor"));
        assert_eq!(nav.history_target(false), None);
        assert_eq!(nav.restore_target(), None);
        nav.remove_sessions(&[SessionId("survivor".into())]);
        assert_eq!(nav.current().unwrap().route, Route::Home);
        assert_eq!(nav.restore_target(), None);
    }

    #[test]
    fn invalidated_active_note_is_empty_and_cannot_be_restored() {
        let mut nav = Navigation::default();
        let slot = nav.open(note("a"), true, false);
        nav.open(note("b"), false, false);
        nav.invalidate(&note("b"));
        assert_eq!(nav.current().unwrap().route, Route::Home);
        nav.close(slot);
        nav.restore();
        assert_ne!(nav.current().unwrap().route, note("b"));
    }

    #[test]
    fn settings_reuse_preserves_and_clears_return_origin() {
        let mut nav = Navigation::default();
        let note = nav.open(note("a"), true, false);
        let settings = nav.open(Route::settings("audio"), true, false);
        assert_eq!(nav.current().unwrap().return_to.as_ref().unwrap().0, note);
        assert_eq!(nav.open(Route::settings("data"), true, false), settings);
        assert_eq!(nav.current().unwrap().return_to.as_ref().unwrap().0, note);
        nav.close(note);
        assert!(nav.current().unwrap().return_to.is_none());
        for old in ["ai", "voice", "dictionary", "personalization"] {
            assert_eq!(
                Route::settings(old),
                Route::Settings("transcription".into())
            );
        }
        assert_eq!(
            Route::settings("intelligence"),
            Route::Settings("intelligence".into())
        );
        for old in ["keyboard", "hotkeys"] {
            assert_eq!(Route::settings(old), Route::Settings("shortcuts".into()));
        }
        assert_eq!(Route::settings("folders"), Route::Folders);
        assert_eq!(Route::settings("removed"), Route::Settings("app".into()));
        assert_eq!(
            Route::settings("referrals"),
            Route::Settings("referrals".into())
        );
    }
}
