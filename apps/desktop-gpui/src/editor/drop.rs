//! Drag and drop between the timeline, notes and chat: shipping's session drag
//! (`chat/context/session-drag.ts`) and its file drops (`packages/editor/src/plugins/
//! file-handler.ts`, `session/components/note-input/file-handler.ts`).

use std::path::{Path, PathBuf};

use desktop_runtime::SessionId;
use gpui::{Context, SharedString, Window, div, prelude::*, px};

use crate::ui::theme::{radius, theme};

/// A timeline note being dragged: chat adds it as context, the editor mentions it.
#[derive(Clone, Debug)]
pub struct SessionDrag {
    pub id: SessionId,
    pub title: SharedString,
}

impl SessionDrag {
    /// Shipping's `writeSessionContextDragData` labels an untitled note "Untitled".
    pub fn new(id: SessionId, title: &str) -> Self {
        let title = title.trim();
        Self {
            id,
            title: if title.is_empty() { "Untitled" } else { title }
                .to_owned()
                .into(),
        }
    }

    pub fn localized(id: SessionId, title: &str, cx: &gpui::App) -> Self {
        let title = title.trim();
        Self {
            id,
            title: if title.is_empty() {
                crate::i18n::t_shared("Untitled", cx)
            } else {
                title.to_owned().into()
            },
        }
    }
}

/// The ghost under the pointer, like the browser's drag image of the timeline item.
impl Render for SessionDrag {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        div()
            .max_w(px(240.))
            .px_3()
            .py_2()
            .rounded(radius::MD)
            .bg(colors.accent)
            .text_sm()
            .text_color(colors.foreground)
            .opacity(0.75)
            .truncate()
            .child(self.title.clone())
    }
}

/// An editor block (image or file attachment) being dragged to reorder inside the note.
#[derive(Clone, Debug)]
pub struct BlockDrag {
    pub start: usize,
    pub id: u64,
    pub label: SharedString,
}

impl Render for BlockDrag {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        div()
            .max_w(px(240.))
            .px_3()
            .py_2()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .bg(colors.card)
            .text_sm()
            .text_color(colors.foreground)
            .opacity(0.85)
            .shadow_md()
            .truncate()
            .child(self.label.clone())
    }
}

/// Shipping's `AUDIO_EXTENSIONS` plus `qta`, the types a note accepts as its recording.
const AUDIO: [&str; 10] = [
    "wav", "mp3", "ogg", "opus", "mp4", "m4a", "flac", "webm", "aac", "qta",
];

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| AUDIO.contains(&extension.to_ascii_lowercase().as_str()))
}

/// The note itself takes a single dropped audio file as its recording, so the editor and
/// the chat composer leave such a drop alone.
pub fn note_audio_drop(paths: &[PathBuf]) -> bool {
    matches!(paths, [path] if !path.is_dir() && is_audio(path))
}

/// Filters directories once and routes the first remaining audio file to recording import
/// and every other file to attachments.
pub fn split_dropped_files(paths: &[PathBuf]) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut audio = None;
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            continue;
        }
        if audio.is_none() && is_audio(path) {
            audio = Some(path.clone());
        } else {
            files.push(path.clone());
        }
    }
    (audio, files)
}

/// Shipping's `getAudioDrop`: the first audio file belongs to the note's recording; every
/// other file is attached where it was dropped.
pub fn attachable(paths: &[PathBuf]) -> Vec<PathBuf> {
    split_dropped_files(paths).1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_drops_follow_shipping_types_and_leave_the_rest_to_attach() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert!(note_audio_drop(&paths(&["/tmp/Call.M4A"])));
        assert!(note_audio_drop(&paths(&["/tmp/voice-note.opus"])));
        assert!(note_audio_drop(&paths(&["/tmp/voice.qta"])));
        assert!(!note_audio_drop(&paths(&["/tmp/photo.png"])));
        assert!(!note_audio_drop(&paths(&["/tmp/a.mp3", "/tmp/b.png"])));
        assert_eq!(
            attachable(&paths(&["/tmp/a.png", "/tmp/b.wav", "/tmp/c.mp3"])),
            paths(&["/tmp/a.png", "/tmp/c.mp3"])
        );
        assert_eq!(
            SessionDrag::new(SessionId("s".into()), "  ").title,
            "Untitled"
        );

        let dir = tempfile::tempdir().unwrap();
        let audio_dir = dir.path().join("archive.mp3");
        std::fs::create_dir(&audio_dir).unwrap();
        let wav = dir.path().join("meeting.wav");
        std::fs::write(&wav, b"").unwrap();
        let doc = dir.path().join("notes.pdf");
        std::fs::write(&doc, b"").unwrap();
        assert!(!note_audio_drop(std::slice::from_ref(&audio_dir)));
        let (audio, files) = split_dropped_files(&[audio_dir, wav.clone(), doc.clone()]);
        assert_eq!(audio, Some(wav));
        assert_eq!(files, vec![doc]);
    }
}
