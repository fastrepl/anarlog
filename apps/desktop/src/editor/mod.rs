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
pub use pane::{EditorPane, EditorReadOnlyLocks, EditorReadOnlyReason};

#[cfg(test)]
mod pane_tests;
#[cfg(test)]
mod tests;

const MESSAGE_TEMPLATES: [(&str, &str, &str, &str); 13] = [
    (
        "Document watch stopped: ",
        "",
        "Document watch stopped: {error}",
        "error",
    ),
    (
        "Unsaved changes: ",
        " Draft retained; retry or resolve the external revision.",
        "Unsaved changes: {error} Draft retained; retry or resolve the external revision.",
        "error",
    ),
    (
        "Draft retained. Cannot load the conflicting revision: ",
        "",
        "Draft retained. Cannot load the conflicting revision: {error}",
        "error",
    ),
    (
        "",
        " overlapping block conflicts require manual resolution. Both revisions retained.",
        "{count} overlapping block conflicts require manual resolution. Both revisions retained.",
        "count",
    ),
    (
        "Unsupported stored format: ",
        ". Original bytes retained read-only.",
        "Unsupported stored format: {format}. Original bytes retained read-only.",
        "format",
    ),
    (
        "Unsupported stored format: ",
        "",
        "Unsupported stored format: {format}",
        "format",
    ),
    (
        "Invalid child in ",
        "; original retained read-only",
        "Invalid child in {kind}; original retained read-only",
        "kind",
    ),
    (
        "Invalid JSON: ",
        "; original retained",
        "Invalid JSON: {error}; original retained",
        "error",
    ),
    (
        "HTML contains ",
        "; paste as plain text to omit it",
        "HTML contains {tag}; paste as plain text to omit it",
        "tag",
    ),
    (
        "Transcript edit not saved: ",
        "",
        "Transcript edit not saved: {error}",
        "error",
    ),
    (
        "Segments not merged: ",
        "",
        "Segments not merged: {error}",
        "error",
    ),
    (
        "People unavailable: ",
        "",
        "People unavailable: {error}",
        "error",
    ),
    (
        "Speaker not assigned: ",
        "",
        "Speaker not assigned: {error}",
        "error",
    ),
];

fn display_message(message: &str, locale: &'static str) -> String {
    for (prefix, suffix, msgid, name) in MESSAGE_TEMPLATES {
        if let Some(value) = message
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .filter(|value| {
                !value.is_empty() && (name != "count" || value.bytes().all(|b| b.is_ascii_digit()))
            })
        {
            let value = if name == "error" {
                crate::i18n::t_for(locale, value)
            } else {
                value.into()
            };
            return crate::i18n::tf_for(locale, msgid, &[(name, &value)]);
        }
    }
    crate::i18n::t_for(locale, message).into_owned()
}
