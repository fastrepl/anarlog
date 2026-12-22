use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anlg_local_model::{LocalModel, WhisperModel};
use desktop_runtime::ServiceError;
use gpui::{App, SharedString};
use serde_json::Value;

use crate::{
    i18n::{self, LocalizedText},
    launch::Storage,
    meeting::config::{ProviderKind, Setup},
    product::settings::Snapshot,
};

pub const NO_TRANSCRIPTION_MODEL: &str = "On-device transcription isn't ready on this computer. Ask your IT team to check the transcription model.";
pub const NO_LANGUAGE_MODEL: &str = "On-device summaries and chat aren't ready on this computer. Ask your IT team to check the language model.";
pub const RECORDINGS_OFF: &str = "Anarlog transcribes the saved recording on this computer, so it can't record while Keep recordings is set to Don't save. Choose how long to keep recordings.";
pub const QUEUE_FULL: &str = "Other recordings are still being transcribed. This recording is saved, so transcribe it once they finish.";
pub const STILL_WORKING: &str =
    "Anarlog is still working on this recording. Its transcript appears when it finishes.";
pub const EXPORT_ELSEWHERE: &str = "Your organization keeps Anarlog on this computer. Choose an export folder on one of this computer's own drives.";
pub(crate) const MESSAGES: [&str; 7] = [
    NO_TRANSCRIPTION_MODEL,
    NO_LANGUAGE_MODEL,
    RECORDINGS_OFF,
    QUEUE_FULL,
    STILL_WORKING,
    EXPORT_ELSEWHERE,
    anlg_http::REFUSED,
];
const TRANSCRIPTION_MODELS: [WhisperModel; 7] = [
    WhisperModel::QuantizedLargeTurbo,
    WhisperModel::QuantizedSmall,
    WhisperModel::QuantizedBase,
    WhisperModel::QuantizedTiny,
    WhisperModel::QuantizedSmallEn,
    WhisperModel::QuantizedBaseEn,
    WhisperModel::QuantizedTinyEn,
];

struct Folders {
    models: PathBuf,
    engine: Option<PathBuf>,
}

static FOLDERS: OnceLock<Folders> = OnceLock::new();
static POLICY_ERROR: OnceLock<String> = OnceLock::new();
static LINK_REFUSED: AtomicBool = AtomicBool::new(false);

pub fn enforce(storage: &Storage) {
    let machine_dir = match anlg_db_app::managed_policy(&storage.database_dir) {
        Ok(policy) if !policy.is_device_only() => return,
        Ok(policy) => policy.machine_dir,
        Err(error) => {
            let _ = POLICY_ERROR.set(error.to_string());
            None
        }
    };
    anlg_http::restrict_to_this_device();
    let folders = match machine_dir {
        Some(dir) => Folders {
            models: dir.join("models"),
            engine: Some(dir.join("engine")),
        },
        None => Folders {
            models: storage.root.join("models"),
            engine: None,
        },
    };
    let _ = FOLDERS.set(folders);
}

pub fn policy_error() -> Option<&'static str> {
    POLICY_ERROR.get().map(String::as_str)
}

pub fn translated(message: &str, cx: &App) -> Option<LocalizedText> {
    MESSAGES
        .into_iter()
        .find(|known| *known == message)
        .map(|known| i18n::t_resolved(known, cx))
}

pub fn display(message: impl Into<SharedString>, cx: &App) -> SharedString {
    let message = message.into();
    translated(&message, cx).map_or(message, |known| known.text.into())
}

pub fn is_enforced() -> bool {
    anlg_http::is_device_only()
}

pub fn models_dir() -> Option<PathBuf> {
    FOLDERS.get().map(|folders| folders.models.clone())
}

pub fn language_engine() -> Option<PathBuf> {
    let engine = FOLDERS.get()?.engine.as_ref()?;
    Some(engine.join(format!("llama-server{}", std::env::consts::EXE_SUFFIX)))
}

pub fn transcription_models() -> Vec<LocalModel> {
    let Some(models) = models_dir() else {
        return Vec::new();
    };
    TRANSCRIPTION_MODELS
        .into_iter()
        .filter(|model| {
            std::fs::metadata(models.join("stt").join(model.file_name()))
                .is_ok_and(|file| file.is_file() && file.len() == model.model_size_bytes())
        })
        .map(LocalModel::Whisper)
        .collect()
}

pub fn language_models() -> Vec<String> {
    models_dir().map_or_else(Vec::new, |models| language_models_in(&models.join("llm")))
}

fn language_models_in(dir: &Path) -> Vec<String> {
    let mut models: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            let mut magic = [0; 4];
            name.ends_with(".gguf")
                && !name.starts_with("mmproj")
                && File::open(dir.join(name))
                    .and_then(|mut file| file.read_exact(&mut magic))
                    .is_ok()
                && &magic == b"GGUF"
        })
        .collect();
    models.sort();
    models
}

pub fn language_model(name: &str) -> Option<PathBuf> {
    language_models()
        .iter()
        .any(|model| model == name)
        .then(|| Some(models_dir()?.join("llm").join(name)))?
}

fn installed(kind: ProviderKind) -> Vec<String> {
    match kind {
        ProviderKind::Stt => transcription_models()
            .iter()
            .map(|model| model.cli_name().to_owned())
            .collect(),
        ProviderKind::Llm => language_models(),
    }
}

pub fn is_installed(kind: ProviderKind, model: &str) -> bool {
    installed(kind).iter().any(|installed| installed == model)
}

pub fn missing(kind: ProviderKind) -> ServiceError {
    match kind {
        ProviderKind::Stt => Setup::DeviceModel.into(),
        ProviderKind::Llm => ServiceError::Failed(NO_LANGUAGE_MODEL.into()),
    }
}

pub fn provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Stt => "local_file",
        ProviderKind::Llm => "local",
    }
}

pub fn confine(snapshot: &mut Snapshot) {
    if !is_enforced() {
        return;
    }
    for kind in [ProviderKind::Stt, ProviderKind::Llm] {
        confine_to(snapshot, kind, &installed(kind));
    }
}

fn confine_to(snapshot: &mut Snapshot, kind: ProviderKind, installed: &[String]) {
    let only = provider(kind);
    let was_local = {
        let Some(provider) = snapshot.get_mut(&format!("current_{}_provider", kind.key())) else {
            return;
        };
        if provider.source == "Managed" && provider.value != only {
            return;
        }
        std::mem::replace(&mut provider.value, only.into()) == only
    };
    let Some(model) = snapshot.get_mut(&format!("current_{}_model", kind.key())) else {
        return;
    };
    let is_usable = was_local && installed.iter().any(|name| model.value == name.as_str());
    if model.source != "Managed" && !is_usable {
        model.value = Value::from(installed.first().cloned().unwrap_or_default());
    }
}

pub fn recordings_off(snapshot: &Snapshot) -> bool {
    is_enforced() && keeps_nothing(snapshot)
}

fn keeps_nothing(snapshot: &Snapshot) -> bool {
    snapshot
        .get("audio_retention")
        .is_some_and(|setting| setting.value == "none")
}

pub fn permits_link(target: &str) -> bool {
    if !is_enforced() || stays_on_device(target, is_local_drive) {
        return true;
    }
    LINK_REFUSED.store(true, Ordering::Relaxed);
    false
}

pub fn take_refused_link() -> bool {
    LINK_REFUSED.swap(false, Ordering::Relaxed)
}

pub fn permits_folder(folder: &Path) -> bool {
    !is_enforced() || is_local_path(&folder.to_string_lossy(), is_local_drive)
}

pub fn check_export(path: &Path) -> Result<(), ServiceError> {
    if permits_folder(path) {
        Ok(())
    } else {
        Err(ServiceError::Failed(EXPORT_ELSEWHERE.into()))
    }
}

fn stays_on_device(target: &str, is_local_drive: impl Fn(char) -> bool) -> bool {
    if target.contains(char::is_control) {
        return false;
    }
    let target = target.trim();
    let link = target.replace('\\', "/").to_ascii_lowercase();
    if let Some(path) = link.strip_prefix("file:///") {
        let is_plain =
            !path.starts_with(['/', '?']) && !path.contains("%2f") && !path.contains("%5c");
        return is_plain
            && (is_local_path(path, is_local_drive)
                || cfg!(not(target_os = "windows")) && !path.contains(':'));
    }
    link.starts_with("ms-settings:") || is_local_path(target, is_local_drive)
}

fn is_local_path(path: &str, is_local_drive: impl Fn(char) -> bool) -> bool {
    if path.contains(char::is_control) {
        return false;
    }
    let path = path.replace('\\', "/");
    if let Some(rest) = path.strip_prefix('/')
        && !path.starts_with("//?/")
    {
        return cfg!(not(target_os = "windows")) && !rest.starts_with('/');
    }
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    drive_letter(path).is_some_and(|drive| !path[3..].starts_with('/') && is_local_drive(drive))
}

fn drive_letter(path: &str) -> Option<char> {
    let drive = path.chars().next().filter(char::is_ascii_alphabetic)?;
    path[1..].starts_with(":/").then_some(drive)
}

#[cfg(target_os = "windows")]
fn is_local_drive(drive: char) -> bool {
    use windows::{Win32::Storage::FileSystem::QueryDosDeviceW, core::HSTRING};

    is_local_volume(drive, |drive| {
        let name = HSTRING::from(format!("{drive}:"));
        let mut target = vec![0; 32_768];
        // SAFETY: The name is a null-terminated string that outlives the call, and Windows writes at most the buffer's length.
        let length = unsafe { QueryDosDeviceW(&name, Some(&mut target)) };
        let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
        String::from_utf16_lossy(&target[..length])
            .split('\0')
            .next()
            .map(str::to_owned)
    })
}

#[cfg(not(target_os = "windows"))]
fn is_local_drive(_: char) -> bool {
    true
}

#[cfg(any(target_os = "windows", test))]
fn is_local_volume(mut drive: char, target_of: impl Fn(char) -> Option<String>) -> bool {
    for _ in 'a'..='z' {
        let Some(target) = target_of(drive) else {
            return false;
        };
        let target = target.replace('\\', "/").to_ascii_lowercase();
        let Some(folder) = target.strip_prefix("/??/") else {
            return target.starts_with("/device/harddisk");
        };
        let Some(next) = drive_letter(&format!("{folder}/")) else {
            return false;
        };
        drive = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_online_choice_becomes_an_installed_model_without_overriding_a_pin() {
        let row = |id: &str, value: &str, rank: u8| json!({"id": id, "value_json": json!(value).to_string(), "source_rank": rank});
        let installed = ["whisper-small".to_owned(), "whisper-base".to_owned()];
        let model = |rows: &[Value], installed: &[String]| {
            let mut snapshot = crate::product::settings::decode(rows).unwrap();
            confine_to(&mut snapshot, ProviderKind::Stt, installed);
            assert_eq!(snapshot["current_stt_provider"].value, "local_file");
            snapshot["current_stt_model"].value.clone()
        };
        let online = [
            row("current_stt_provider", "deepgram", 0),
            row("current_stt_model", "nova-3-general", 0),
        ];
        assert_eq!(model(&online, &installed), "whisper-small");
        assert_eq!(model(&online, &[]), "");
        let chosen = [
            row("current_stt_provider", "local_file", 0),
            row("current_stt_model", "whisper-base", 0),
        ];
        assert_eq!(model(&chosen, &installed), "whisper-base");
        let mut pinned = chosen.to_vec();
        pinned.push(json!({"id": "current_stt_model", "source_rank": 2}));
        assert_eq!(model(&pinned, &installed[..1]), "whisper-base");
    }

    #[test]
    fn no_save_is_read_from_the_choice_the_recorder_uses() {
        let row = |id: &str, value: Value| json!({"id": id, "value_json": value.to_string(), "source_rank": 0});
        let keeps_nothing =
            |rows: &[Value]| super::keeps_nothing(&crate::product::settings::decode(rows).unwrap());
        assert!(keeps_nothing(&[row("audio_retention", json!("none"))]));
        assert!(keeps_nothing(&[row(
            "legacy_settings_document",
            json!({"general": {"saveAudioAfterMeeting": false}})
        )]));
        assert!(!keeps_nothing(&[]));
        assert!(!keeps_nothing(&[row("save_recordings", json!(false))]));
        assert!(!keeps_nothing(&[
            row("save_recordings", json!(false)),
            row("audio_retention", json!("oneDay")),
        ]));
    }

    #[gpui::test]
    fn only_policy_messages_are_translated_when_an_error_is_shown(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            i18n::set_locale("ko", cx);
            assert_eq!(i18n::t("Main language", cx), "기본 언어");
            assert_eq!(display("Main language", cx), "Main language");
            for message in MESSAGES {
                assert_eq!(display(message, cx), i18n::t(message, cx));
                let wrapped = format!("Note not created: {message}");
                assert_eq!(display(wrapped.clone(), cx), wrapped);
            }
            i18n::set_locale("en", cx);
        });
    }

    #[test]
    fn links_that_leave_the_device_are_told_apart_from_local_files() {
        for link in [
            "https://example.com",
            "mailto:me@example.com",
            "zoommtg://zoom.us/join",
            r"\\server\share\note.md",
            r"  \\server\share\note.md",
            r"\\?\UNC\server\share\note.md",
            r"\\?\GLOBAL\UNC\server\share\note.md",
            r"\\?\GLOBALROOT\Device\Mup\server\share\note.md",
            "www.example.com",
            "file://server/share/note.md",
            "file:////server/share/note.md",
            "file:///%5C%5Cserver/share/note.md",
            "file://server/C:/share/note.md",
            "file://\t//server/share/note.md",
            "a://server/share/note.md",
        ] {
            assert!(!stays_on_device(link, |_| true), "{link}");
        }
        for link in [
            r"C:\Users\me\note.md",
            r"\\?\C:\Users\me\note.md",
            "file:///C:/Users/me/note.md",
            "ms-settings:privacy-microphone",
        ] {
            assert!(stays_on_device(link, |_| true), "{link}");
        }
        for path in ["/home/me/note.md", "file:///home/me/note.md"] {
            assert_eq!(
                stays_on_device(path, |_| true),
                cfg!(not(target_os = "windows")),
                "{path}"
            );
        }
    }

    #[test]
    fn a_drive_letter_is_local_only_when_it_leads_to_a_disk_here() {
        let target_of = |drive: char| {
            let target = match drive.to_ascii_lowercase() {
                'c' => r"\Device\HarddiskVolume3",
                'e' => r"\Device\HarddiskDmVolumes\PhysicalDmVolumes\BlockVolume1",
                's' => r"\??\C:\Projects",
                'r' => r"\??\C:",
                'z' => r"\Device\LanmanRedirector\;Z:000000000004a1b2\server\share",
                'y' => r"\Device\Mup\;WebDavRedirector\;Y:0\server\share",
                't' => r"\??\Z:\Team",
                'u' => r"\??\UNC\server\share",
                'v' => r"\??\W:\",
                'w' => r"\??\V:\",
                _ => return None,
            };
            Some(target.to_owned())
        };
        let is_local = |drive| is_local_volume(drive, target_of);
        for path in [
            r"C:\Users\me\Downloads",
            r"c:/Users/me/Downloads",
            r"\\?\C:\Users\me",
            r"E:\Exports",
            r"S:\Exports",
            r"R:\Exports",
        ] {
            assert!(is_local_path(path, is_local), "{path}");
        }
        for path in [
            r"Z:\Exports",
            r"\\?\Z:\Exports",
            r"Y:\Exports",
            r"T:\Exports",
            r"U:\Exports",
            r"V:\Exports",
            r"Q:\Exports",
            r"C:Exports",
            r"Exports",
            r"\\server\share\Exports",
            r"\\?\UNC\server\share\Exports",
            r"\\.\C:\Exports",
            "",
        ] {
            assert!(!is_local_path(path, is_local), "{path}");
        }
        assert!(!stays_on_device("file:///Z:/Exports/note.md", is_local));
        assert!(!stays_on_device(r"Z:\Exports\note.md", is_local));
        assert!(stays_on_device("file:///C:/Exports/note.md", is_local));
    }

    #[test]
    fn only_readable_gguf_files_are_offered_for_summaries() {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in [
            ("b.gguf", &b"GGUF model"[..]),
            ("a.gguf", b"GGUF model"),
            ("cut.gguf", b"GG"),
            ("page.gguf", b"<html>"),
            ("mmproj-a.gguf", b"GGUF model"),
            ("notes.txt", b"GGUF"),
        ] {
            std::fs::write(dir.path().join(name), contents).unwrap();
        }
        assert_eq!(language_models_in(dir.path()), ["a.gguf", "b.gguf"]);
        assert!(language_models_in(&dir.path().join("none")).is_empty());
    }
}
