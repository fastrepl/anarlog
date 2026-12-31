pub mod assets;
pub mod automation_runner;
pub mod automations;
pub mod calendar;
pub mod calendar_accounts;
pub(crate) mod calendar_rules;
pub mod calendar_sidebar;
pub mod catalog_icons;
pub mod changelog;
pub(crate) mod chat_folders;
pub(crate) mod contacts;
pub mod edit_review;
pub mod folder_picker;
pub mod folders;
pub mod folders_view;
mod format_examples;
mod icon_picker;
mod layout;
mod library;
pub mod mutations;
pub mod navigation;
mod note_lock;
pub mod notes;
mod open_note;
mod page_width;
#[cfg(test)]
mod persistence_tests;
mod picker;
pub mod pins;
pub mod proposals;
pub mod resource_list;
mod search;
pub(crate) mod series_template_picker;
mod shell;
mod sidebar;
mod star_prompt;
pub mod task;
mod template_text;
pub mod templates;
pub mod templates_view;
pub(crate) mod timeline;
mod undo_delete;

pub use contacts::facehash;
pub(crate) use layout::navigation_column_width;
#[cfg(test)]
pub(crate) use library::OpenNote;
pub use open_note::meeting_records::MeetingRecords;
pub(crate) use open_note::{
    NoteEvent, NoteView, SummaryEvent, SummaryJobs, summary_has_content, summary_unwritten,
};
pub(crate) use shell::{
    GoBack, GoForward, KEY_CONTEXT, OpenPicker, RECORDING_MISSED, ToggleChat, ToggleSidebar,
    library_not_opened, shortcut_hint,
};
pub use shell::{StartupNoteList, WorkspaceAction, WorkspaceView};
pub(crate) use sidebar::nav_item;
