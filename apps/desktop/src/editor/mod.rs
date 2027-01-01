pub mod accessibility;
mod app_link;
mod attachments;
mod clipboard;
pub mod comment_anchors;
pub mod document;
pub mod drop;
pub mod find;
pub mod holds;
mod html;
pub mod icons;
mod input;
pub mod menu;
pub mod model;
mod pane;
pub mod persistence;
mod placement;
mod sequence;
mod services;
pub(crate) mod surface;
mod tasks;
pub mod title;
pub mod transcript;
mod transform;

pub use attachments::{
    AttachmentBackupStatus, AttachmentCloudBackup, AttachmentPreview, AttachmentPreviewError,
    AttachmentService,
};
pub(crate) use clipboard::system_address;
pub(crate) use pane::FLUSH_NOT_READY;
pub use pane::{EditorPane, EditorReadOnlyLocks, EditorReadOnlyReason};
pub(crate) use services::{WATCH_NOTICE_DELAY, WATCH_RETRY_DELAYS};

#[cfg(test)]
mod pane_tests;
#[cfg(test)]
mod tests;
