use std::{
    borrow::Cow,
    cell::OnceCell,
    io::Read,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use icu_plurals::{PluralCategory, PluralRules};

use gpui::{
    AnyElement, App, Bounds, Context, Element, ElementId, Entity, Global, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, Render, SharedString, Subscription, Window,
    accesskit,
};

pub const SOURCE_LOCALE: &str = "en";

pub const SUPPORTED_DISPLAY_LOCALES: &[&str] = &[
    "af", "am", "ar", "as", "az", "ba", "be", "bg", "bn", "bo", "br", "bs", "ca", "cs", "cy", "da",
    "de", "el", "en", "es", "et", "eu", "fa", "ff", "fi", "fo", "fr", "ga", "gl", "gu", "ha", "he",
    "hi", "hr", "ht", "hu", "hy", "id", "ig", "is", "it", "ja", "jv", "ka", "kk", "km", "kn", "ko",
    "ku", "ky", "la", "lb", "lg", "ln", "lo", "lt", "lv", "mg", "mi", "mk", "ml", "mn", "mr", "ms",
    "mt", "my", "ne", "nl", "nn", "no", "ny", "oc", "or", "pa", "pl", "ps", "pt", "ro", "ru", "sa",
    "sd", "si", "sk", "sl", "sn", "so", "sq", "sr", "su", "sv", "sw", "ta", "te", "tg", "th", "tk",
    "tl", "tr", "tt", "uk", "ur", "uz", "vi", "wo", "xh", "yi", "yo", "zh", "zu",
];

const fn find_source_locale_index() -> usize {
    let mut index = 0;
    while index < SUPPORTED_DISPLAY_LOCALES.len() {
        let candidate = SUPPORTED_DISPLAY_LOCALES[index].as_bytes();
        let target = SOURCE_LOCALE.as_bytes();
        if candidate.len() == target.len() && candidate[0] == target[0] && candidate[1] == target[1]
        {
            return index;
        }
        index += 1;
    }
    panic!("SOURCE_LOCALE must be in SUPPORTED_DISPLAY_LOCALES")
}

const EN_LOCALE_INDEX: usize = find_source_locale_index();

static ACTIVE_LOCALE_INDEX: AtomicUsize = AtomicUsize::new(EN_LOCALE_INDEX);

const COMPRESSED_CATALOGS: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/i18n_catalogs.bin.gz"));

struct LocaleCatalog {
    code: String,
    entries: Vec<(u32, String)>,
}

struct Catalog {
    msgids: Vec<String>,
    locales: Vec<LocaleCatalog>,
    en_index: usize,
}

impl Catalog {
    fn decode(compressed: &[u8]) -> anyhow::Result<Self> {
        let mut decoder = flate2::read::GzDecoder::new(compressed);
        let mut data = Vec::new();
        decoder.read_to_end(&mut data)?;

        let mut cursor = 0usize;
        let read_bytes = |cursor: &mut usize, len: usize| -> anyhow::Result<&[u8]> {
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| anyhow::anyhow!("i18n catalog length overflow"))?;
            let slice = data
                .get(*cursor..end)
                .ok_or_else(|| anyhow::anyhow!("unexpected EOF in i18n catalog"))?;
            *cursor = end;
            Ok(slice)
        };
        let read_u16 = |cursor: &mut usize| -> anyhow::Result<u16> {
            let bytes = read_bytes(cursor, 2)?;
            Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
        };
        let read_u32 = |cursor: &mut usize| -> anyhow::Result<u32> {
            let bytes = read_bytes(cursor, 4)?;
            Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        };
        let read_str = |cursor: &mut usize, len: usize| -> anyhow::Result<String> {
            let bytes = read_bytes(cursor, len)?;
            Ok(std::str::from_utf8(bytes)?.to_owned())
        };

        let magic = read_bytes(&mut cursor, 4)?;
        anyhow::ensure!(magic == b"ANLG", "invalid i18n catalog header");
        let version = read_u32(&mut cursor)?;
        anyhow::ensure!(version == 1, "unsupported i18n catalog version {version}");
        let msgid_count = read_u32(&mut cursor)? as usize;
        let locale_count = read_u32(&mut cursor)? as usize;

        let mut msgids = Vec::with_capacity(msgid_count);
        for _ in 0..msgid_count {
            let len = read_u32(&mut cursor)? as usize;
            msgids.push(read_str(&mut cursor, len)?);
        }

        let mut locales = Vec::with_capacity(locale_count);
        let mut en_index = None;
        for index in 0..locale_count {
            let code_len = read_u16(&mut cursor)? as usize;
            let entry_count = read_u32(&mut cursor)? as usize;
            let code = read_str(&mut cursor, code_len)?;
            if code == SOURCE_LOCALE {
                en_index = Some(index);
            }
            let mut entries = Vec::with_capacity(entry_count);
            for _ in 0..entry_count {
                let msgid_index = read_u32(&mut cursor)?;
                let text_len = read_u32(&mut cursor)? as usize;
                let text = read_str(&mut cursor, text_len)?;
                entries.push((msgid_index, text));
            }
            locales.push(LocaleCatalog { code, entries });
        }

        let en_index = en_index.ok_or_else(|| anyhow::anyhow!("missing en i18n catalog"))?;
        Ok(Self {
            msgids,
            locales,
            en_index,
        })
    }

    fn lookup_resolved(
        &'static self,
        locale: &'static str,
        msgid: &str,
    ) -> Option<(&'static str, &'static str)> {
        let msgid_index = self
            .msgids
            .binary_search_by(|candidate| candidate.as_str().cmp(msgid))
            .ok()? as u32;
        if let Ok(locale_index) = self
            .locales
            .binary_search_by(|candidate| candidate.code.as_str().cmp(locale))
            && let Ok(entry_index) = self.locales[locale_index]
                .entries
                .binary_search_by_key(&msgid_index, |(idx, _)| *idx)
        {
            return Some((
                self.locales[locale_index].entries[entry_index].1.as_str(),
                locale,
            ));
        }
        if locale != SOURCE_LOCALE
            && let Ok(entry_index) = self.locales[self.en_index]
                .entries
                .binary_search_by_key(&msgid_index, |(idx, _)| *idx)
        {
            return Some((
                self.locales[self.en_index].entries[entry_index].1.as_str(),
                SOURCE_LOCALE,
            ));
        }
        None
    }
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        Catalog::decode(COMPRESSED_CATALOGS).expect("compiled i18n catalogs must be valid")
    })
}

pub fn loaded_locale_count() -> usize {
    catalog().locales.len()
}

pub fn catalog_msgid_count() -> usize {
    catalog().msgids.len()
}

pub fn resolve_display_locale(raw: &str) -> &'static str {
    if raw.is_empty() {
        return SOURCE_LOCALE;
    }

    let mut subtags = raw.split(['-', '_']);
    let Some(first) = subtags.next() else {
        return SOURCE_LOCALE;
    };
    if !(2..=3).contains(&first.len()) || !first.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return SOURCE_LOCALE;
    }

    let mut canonical = first.to_ascii_lowercase();
    for subtag in subtags {
        if !(1..=8).contains(&subtag.len())
            || !subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return SOURCE_LOCALE;
        }
        canonical.push('-');
        canonical.push_str(&subtag.to_ascii_lowercase());
    }

    if let Ok(index) = SUPPORTED_DISPLAY_LOCALES.binary_search(&canonical.as_str()) {
        return SUPPORTED_DISPLAY_LOCALES[index];
    }

    let language = first.to_ascii_lowercase();
    let normalized = match language.as_str() {
        "fil" => "tl",
        "bho" => "bh",
        "iw" => "he",
        "in" => "id",
        "ji" => "yi",
        "jw" => "jv",
        "mo" => "ro",
        "cmn" => "zh",
        other => other,
    };

    SUPPORTED_DISPLAY_LOCALES
        .binary_search(&normalized)
        .map_or(SOURCE_LOCALE, |index| SUPPORTED_DISPLAY_LOCALES[index])
}

fn locale_index(locale: &'static str) -> usize {
    SUPPORTED_DISPLAY_LOCALES
        .binary_search(&locale)
        .unwrap_or(EN_LOCALE_INDEX)
}

pub fn is_rtl(locale: &str) -> bool {
    matches!(
        resolve_display_locale(locale),
        "ar" | "fa" | "he" | "ps" | "sd" | "ur" | "yi"
    )
}

fn turkic_lowercase(text: &str) -> String {
    text.replace('I', "ı").replace('İ', "i").to_lowercase()
}

fn greek_uppercase(text: &str) -> String {
    let mut capitals = String::with_capacity(text.len());
    for word in text.split_inclusive(|letter: char| !letter.is_alphabetic()) {
        if matches!(
            word.trim_end_matches(|letter: char| !letter.is_alphabetic()),
            "ή" | "Ή"
        ) {
            capitals.push_str(&word.to_uppercase());
            continue;
        }
        let mut accent_dropped = false;
        for letter in word.chars() {
            let unaccented = match letter {
                'ά' | 'Ά' => Some('Α'),
                'έ' | 'Έ' => Some('Ε'),
                'ή' | 'Ή' => Some('Η'),
                'ί' | 'Ί' => Some('Ι'),
                'ό' | 'Ό' => Some('Ο'),
                'ύ' | 'Ύ' => Some('Υ'),
                'ώ' | 'Ώ' => Some('Ω'),
                'ΐ' => Some('Ϊ'),
                'ΰ' => Some('Ϋ'),
                _ => None,
            };
            match (unaccented, letter) {
                (Some(capital), _) => capitals.push(capital),
                (None, 'ι' | 'Ι') if accent_dropped => capitals.push('Ϊ'),
                (None, 'υ' | 'Υ') if accent_dropped => capitals.push('Ϋ'),
                _ => capitals.extend(letter.to_uppercase()),
            }
            accent_dropped = unaccented.is_some();
        }
    }
    capitals
}

pub fn label_folds(locale: &str) -> &'static [fn(&str) -> String] {
    match resolve_display_locale(locale) {
        "az" | "tr" => &[str::to_lowercase, turkic_lowercase],
        _ => &[str::to_lowercase],
    }
}

pub fn label_contains(label: &str, query: &str, locale: &str) -> bool {
    label_folds(locale)
        .iter()
        .any(|fold| fold(label).contains(&fold(query)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocaleState {
    locale: &'static str,
}

impl Default for LocaleState {
    fn default() -> Self {
        Self {
            locale: SOURCE_LOCALE,
        }
    }
}

impl LocaleState {
    pub fn new(raw: &str) -> Self {
        Self {
            locale: resolve_display_locale(raw),
        }
    }

    pub fn locale(&self) -> &'static str {
        self.locale
    }

    pub fn is_rtl(&self) -> bool {
        is_rtl(self.locale)
    }
}

impl Global for LocaleState {}

pub fn current_locale(cx: &App) -> &'static str {
    cx.try_global::<LocaleState>()
        .map_or(SOURCE_LOCALE, LocaleState::locale)
}

pub fn active_locale() -> &'static str {
    let index = ACTIVE_LOCALE_INDEX.load(Ordering::Acquire);
    SUPPORTED_DISPLAY_LOCALES
        .get(index)
        .copied()
        .unwrap_or(SOURCE_LOCALE)
}

pub fn set_locale(raw: &str, cx: &mut App) -> &'static str {
    let next = resolve_display_locale(raw);
    let previous = cx.try_global::<LocaleState>().map(LocaleState::locale);
    ACTIVE_LOCALE_INDEX.store(locale_index(next), Ordering::Release);
    if previous == Some(next) {
        return next;
    }
    cx.set_global(LocaleState { locale: next });
    cx.refresh_windows();
    next
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalizedText {
    pub text: &'static str,
    pub locale: &'static str,
}

impl LocalizedText {
    pub const fn english(text: &'static str) -> Self {
        Self {
            text,
            locale: SOURCE_LOCALE,
        }
    }

    pub fn to_uppercase(self) -> String {
        match self.locale {
            "az" | "tr" => self.text.replace('i', "İ").to_uppercase(),
            "el" => greek_uppercase(self.text),
            _ => self.text.to_uppercase(),
        }
    }
}

pub fn t_resolved_for(locale: &str, msgid: &'static str) -> LocalizedText {
    let locale = resolve_display_locale(locale);
    match catalog().lookup_resolved(locale, msgid) {
        Some((text, resolved_locale)) => LocalizedText {
            text,
            locale: resolved_locale,
        },
        None => LocalizedText::english(msgid),
    }
}

pub fn t_resolved(msgid: &'static str, cx: &App) -> LocalizedText {
    t_resolved_for(current_locale(cx), msgid)
}

pub fn t_static(locale: &str, msgid: &'static str) -> &'static str {
    t_resolved_for(locale, msgid).text
}

pub fn t_for(locale: &str, msgid: &str) -> Cow<'static, str> {
    let locale = resolve_display_locale(locale);
    match catalog().lookup_resolved(locale, msgid) {
        Some((translated, _)) => Cow::Borrowed(translated),
        None => Cow::Owned(msgid.to_owned()),
    }
}

pub fn t_for_shared(locale: &str, msgid: &'static str) -> SharedString {
    SharedString::new_static(t_static(locale, msgid))
}

pub fn t(msgid: &'static str, cx: &App) -> &'static str {
    t_static(current_locale(cx), msgid)
}

pub fn t_shared(msgid: &'static str, cx: &App) -> SharedString {
    SharedString::new_static(t(msgid, cx))
}

pub fn tf_resolved_for(locale: &str, msgid: &str, args: &[(&str, &str)]) -> (String, &'static str) {
    let locale = resolve_display_locale(locale);
    let (template, resolved_locale) = match catalog().lookup_resolved(locale, msgid) {
        Some((translated, resolved_locale)) => (Cow::Borrowed(translated), resolved_locale),
        None => (Cow::Owned(msgid.to_owned()), SOURCE_LOCALE),
    };
    (
        format_template(&template, args, resolved_locale),
        resolved_locale,
    )
}

pub fn tf_resolved(msgid: &str, args: &[(&str, &str)], cx: &App) -> (String, &'static str) {
    tf_resolved_for(current_locale(cx), msgid, args)
}

pub fn tf_for(locale: &str, msgid: &str, args: &[(&str, &str)]) -> String {
    tf_resolved_for(locale, msgid, args).0
}

pub fn tf(msgid: &str, args: &[(&str, &str)], cx: &App) -> String {
    tf_for(current_locale(cx), msgid, args)
}

pub fn service_error_for(
    locale: &str,
    error: &desktop_runtime::ServiceError,
) -> (String, &'static str) {
    use desktop_runtime::ServiceError;
    let fixed = |msgid: &'static str| {
        let text = t_resolved_for(locale, msgid);
        (text.text.to_owned(), text.locale)
    };
    match error {
        ServiceError::Busy => fixed(
            "The runtime is starting or its work queue is full. Wait for readiness or pending work.",
        ),
        ServiceError::Closed => fixed("The runtime is closed."),
        ServiceError::Cancelled => fixed("Request cancelled."),
        ServiceError::Conflict => fixed("The record changed or was removed. Reload before saving."),
        ServiceError::Unsupported(reason) => tf_resolved_for(
            locale,
            "Unsupported: {reason}",
            &[("reason", &t_for(locale, reason))],
        ),
        ServiceError::Failed(message) | ServiceError::NotStarted(message) => {
            message_resolved_for(locale, message)
        }
    }
}

pub const INVALID_RECORDING_SHORTCUT: &str = "Invalid recording shortcut: {error}";
pub const RECORDING_SHORTCUT_UNAVAILABLE: &str =
    "Could not register recording shortcut. It may be used by another app: {error}";
pub const DICTATION_SHORTCUT_UNAVAILABLE: &str =
    "Could not register dictation shortcut. It may be used by another app: {error}";
pub const SHORTCUT_LISTEN_FAILED: &str = "Could not listen for global shortcuts: {error}";
pub const SHORTCUT_SESSION_CREATE_FAILED: &str =
    "Could not create desktop shortcut session: {error}";
pub const SHORTCUT_SESSION_WATCH_FAILED: &str = "Could not watch desktop shortcut session: {error}";
pub const WAYLAND_SHORTCUT_SETUP_FAILED: &str = "Wayland global shortcut setup failed: {error}";
pub const INVALID_DICTATION_SHORTCUT: &str = "Invalid dictation shortcut: {error}";
pub const WAYLAND_KEY_UNSUPPORTED: &str =
    "The {code} key is not supported for Wayland global shortcuts. Choose another key.";
pub const MICROPHONE_CAPTURE_FAILED: &str = "microphone capture failed: {error}";
pub const VOICE_RECORDING_FAILED: &str = "voice recording failed: {error}";
pub const UPDATE_INSTALL_FAILED: &str = "The update failed to install: {reason}";
pub const UPDATE_DEPENDENCIES_UNAVAILABLE: &str = "The update needs system packages apt can't install, so Anarlog stays on its current version ({reason}). Run `sudo apt update`, then try the update again.";

pub const CLI_REPLACED_PRESERVED: &str =
    "Another file replaced {path} during installation; it was preserved at {backup}.";
pub const CLI_REPLACED_DURING_INSTALL: &str =
    "Another file replaced {path} during installation. Move it before installing the Anarlog CLI.";
pub const CLI_PATH_TAKEN: &str =
    "Another file already exists at {path}. Move it before installing the Anarlog CLI.";
pub const PATH_TAKEN: &str = "Another file already exists at {path}.";
pub const CLI_BACKUP_PATH_UNAVAILABLE: &str =
    "Could not allocate a unique backup path next to {path}.";
pub const AGENT_NOT_FOUND: &str = "{agent} was not found on this machine.";
pub const CLI_COMMAND_INSPECT_FAILED: &str =
    "Failed to inspect the installed command at {path}: {error}";
pub const CLI_MANAGED_RESOLVE_FAILED: &str = "Failed to resolve the managed CLI at {path}: {error}";
pub const PATH_INSPECT_FAILED: &str = "Failed to inspect {path}: {error}";
pub const PATH_READ_FAILED: &str = "Failed to read {path}: {error}";
pub const CLI_MOVE_ASIDE_FAILED: &str = "Could not move the existing CLI aside to {path}: {error}";
pub const CLI_UPDATE_PREPARE_FAILED: &str = "Could not prepare the CLI update at {path}: {error}";
pub const CLI_COPY_FAILED: &str = "Could not copy the bundled CLI to {path}: {error}";
pub const CLI_MANIFEST_WRITE_FAILED: &str = "Could not write the CLI manifest at {path}: {error}";
pub const CLI_MANAGED_INSTALL_FAILED: &str = "Could not install the managed CLI at {path}: {error}";
pub const CLI_INSTALL_FAILED: &str = "Could not install the CLI at {path}: {error}";
pub const CLI_OWNERSHIP_RECORD_FAILED: &str = "Could not record CLI ownership at {path}: {error}";
pub const CLI_EXECUTABLE_FAILED: &str = "Could not make the CLI executable at {path}: {error}";
pub const CLI_COMMAND_PREPARE_FAILED: &str = "Could not prepare the command at {path}: {error}";
pub const CLI_COMMAND_INSTALL_FAILED: &str = "Could not install the command at {path}: {error}";
pub const PATH_CREATE_FAILED: &str = "Could not create {path}: {error}";
pub const PATH_WRITE_FAILED: &str = "Could not write {path}: {error}";
pub const PATH_VARIABLE_READ_FAILED: &str = "Could not read PATH: {error}";
pub const PATH_VARIABLE_UPDATE_FAILED: &str = "Could not update the user PATH: {error}";
pub const USER_ENVIRONMENT_OPEN_FAILED: &str = "Could not open the user environment: {error}";

pub const IMPORT_STOPPED_BY_LARGE_NOTE: &str = "{file} is too large to open as a note, so nothing was imported. Split it into smaller files, then import again.";
pub const IMPORT_STOPPED_BY_NESTED_NOTE: &str = "{file} has lists or quotes nested too deeply to open as a note, so nothing was imported. Use fewer nested levels, then import again.";
pub const WEBHOOK_LIMIT_REACHED: &str = "at most {max} webhook endpoints can be configured";
pub const WEBHOOK_NOT_FOUND: &str = "webhook '{id}' not found";
pub const INTEGRATION_SIGN_IN_TIMED_OUT: &str = "{name} sign-in timed out. Try again.";
pub const NATIVE_STARTUP_TIMED_OUT: &str = "native services did not start within {seconds} seconds";
pub const CLOUD_API_REQUEST_FAILED: &str = "Cloud API request failed ({status}).";
pub const PROVIDER_REQUEST_FAILED: &str = "Provider returned HTTP {status}.";
pub const PROVIDER_RECONNECT_NEEDED: &str =
    "Provider returned HTTP {status}. Reconnect {provider} in Settings → Intelligence.";
const SUBSCRIPTION_EXPIRED: &str = "Your {provider} subscription session expired. Reconnect {provider} in Settings → Intelligence.";

const DETAIL_HIDDEN: &[(&str, &str)] = &[
    (
        "{provider} subscription refresh failed ({status} {detail}). Try again.",
        "{provider} subscription refresh failed (HTTP {status}). Try again.",
    ),
    (
        "Your {provider} subscription session expired ({detail}). Reconnect {provider} in Settings → Intelligence.",
        SUBSCRIPTION_EXPIRED,
    ),
    (
        "ChatGPT plan usage doesn't support this request ({detail}).",
        "ChatGPT plan usage doesn't support this request.",
    ),
    (
        "Google Antigravity ended the reply without finishing it ({detail}).",
        "Google Antigravity ended the reply without finishing it.",
    ),
];

const MESSAGE_TEMPLATES: &[&str] = &[
    "The update failed to install: {reason} Run `sudo apt update`, then try the update again.",
    INVALID_RECORDING_SHORTCUT,
    RECORDING_SHORTCUT_UNAVAILABLE,
    DICTATION_SHORTCUT_UNAVAILABLE,
    SHORTCUT_LISTEN_FAILED,
    SHORTCUT_SESSION_CREATE_FAILED,
    SHORTCUT_SESSION_WATCH_FAILED,
    WAYLAND_SHORTCUT_SETUP_FAILED,
    INVALID_DICTATION_SHORTCUT,
    WAYLAND_KEY_UNSUPPORTED,
    MICROPHONE_CAPTURE_FAILED,
    VOICE_RECORDING_FAILED,
    UPDATE_INSTALL_FAILED,
    UPDATE_DEPENDENCIES_UNAVAILABLE,
    CLI_REPLACED_PRESERVED,
    CLI_REPLACED_DURING_INSTALL,
    CLI_PATH_TAKEN,
    PATH_TAKEN,
    CLI_BACKUP_PATH_UNAVAILABLE,
    AGENT_NOT_FOUND,
    CLI_COMMAND_INSPECT_FAILED,
    CLI_MANAGED_RESOLVE_FAILED,
    PATH_INSPECT_FAILED,
    PATH_READ_FAILED,
    CLI_MOVE_ASIDE_FAILED,
    CLI_UPDATE_PREPARE_FAILED,
    CLI_COPY_FAILED,
    CLI_MANIFEST_WRITE_FAILED,
    CLI_MANAGED_INSTALL_FAILED,
    CLI_INSTALL_FAILED,
    CLI_OWNERSHIP_RECORD_FAILED,
    CLI_EXECUTABLE_FAILED,
    CLI_COMMAND_PREPARE_FAILED,
    CLI_COMMAND_INSTALL_FAILED,
    PATH_CREATE_FAILED,
    PATH_WRITE_FAILED,
    PATH_VARIABLE_READ_FAILED,
    PATH_VARIABLE_UPDATE_FAILED,
    USER_ENVIRONMENT_OPEN_FAILED,
    IMPORT_STOPPED_BY_LARGE_NOTE,
    IMPORT_STOPPED_BY_NESTED_NOTE,
    WEBHOOK_LIMIT_REACHED,
    WEBHOOK_NOT_FOUND,
    INTEGRATION_SIGN_IN_TIMED_OUT,
    NATIVE_STARTUP_TIMED_OUT,
    CLOUD_API_REQUEST_FAILED,
    PROVIDER_REQUEST_FAILED,
    PROVIDER_RECONNECT_NEEDED,
    "LiteLLM returned HTTP {status}.",
    "The LiteLLM gateway or its upstream provider failed (HTTP {status}). Try again, or check the gateway's logs.",
    "ChatGPT returned HTTP {status}.",
    "You've reached the ChatGPT plan limit for Anarlog. Check usage in ChatGPT Settings → Usage ({url}).",
    "{provider} subscription changed while refreshing. Try again.",
    "{provider} subscription was disconnected.",
    "{provider} subscription is disconnected.",
    "Could not reach {provider} to refresh your subscription. Check your connection and try again.",
    SUBSCRIPTION_EXPIRED,
    "Couldn't prepare Google Antigravity: {detail}",
    "Couldn't delete Google Antigravity's copy of the conversation: {detail}",
    "{provider} transcription timed out after {seconds} seconds.",
    "Local transcription supports at most {max} audio channels; the recording declares {count}.",
    "Soniqo failed to transcribe all {count} audio channel(s).",
    desktop_runtime::PROFILE_IN_USE,
    desktop_antigravity::REMOVE_FAILED,
    desktop_antigravity::MODEL_LIST_SAVE_FAILED,
    desktop_antigravity::SIGN_IN_UNFINISHED,
    desktop_antigravity::SIGN_IN_REMOVE_FAILED,
    desktop_antigravity::VERSION_TOO_OLD,
    desktop_antigravity::VERSION_UNRECOGNIZED,
    desktop_antigravity::DOWNLOAD_FAILED,
    desktop_antigravity::ARCHIVE_INCOMPLETE,
    "Could not connect {provider} subscription.",
    "{provider} sign-in was cancelled, but previous settings could not be restored ({error}).",
    "Could not save {provider} credentials to secure storage ({keyring_error}), and could not restore previous settings ({rollback_error}).",
    "Could not restore previous {provider} settings ({error}).",
    "Could not remove {provider} credentials from the keyring ({keyring_error}), and could not restore settings ({restore_error}).",
    "You signed in with a different ChatGPT account than the one you picked, so nothing changed. Choose Use another account to add it. {message}",
    "ChatGPT plan use wasn't allowed for Anarlog, so nothing was connected. Connect again and allow Anarlog to use your ChatGPT plan, or add an API key instead. {message}",
    "Sign-in callback listener failed: {error}",
    "Invalid local transcription model: Model file is unavailable: {error}",
    "Could not load the whisper.cpp model: {error}",
    "On-device Whisper can't run on this computer: {message}",
    "On-device Whisper can't run on this computer: {message} Choose a cloud transcription provider instead",
    "{message} Anarlog couldn't check your current ChatGPT connection, so it didn't sign out of that sign-in.",
    "{message} Your current ChatGPT connection is unchanged.",
    "{message} Anarlog signed out of that ChatGPT sign-in.",
    "{message} ChatGPT didn't confirm Anarlog was signed out of that sign-in. You can remove Anarlog in that account's ChatGPT Settings.",
    "{message} ChatGPT didn't confirm Anarlog was signed out of that sign-in. Your current ChatGPT connection is unchanged.",
    "Failed to look up contacts in {provider}",
    "Reconnect {provider} to keep importing",
    "Couldn't start ChatGPT sign-in on this computer: {error}",
    "Installed at {path} and managed by Anarlog.",
    "Install the command at {path}.",
    "Installed at {path} and available in new terminals.",
    "Install the command at {path} and add it to your user PATH.",
    "An existing file at {path} is not managed by this Anarlog build (for example, an older CLI install). Replace it to upgrade while keeping the existing file as a backup.",
    "Another {exe_name} at {shadow} appears earlier on PATH than {path}. Remove or reorder it, or run {path} directly.",
];

pub fn source_message(template: &'static str, args: &[(&str, &str)]) -> String {
    debug_assert!(MESSAGE_TEMPLATES.contains(&template));
    format_template(template, args, SOURCE_LOCALE)
}

pub fn message_resolved_for(locale: &str, message: &str) -> (String, &'static str) {
    if let Some((text, resolved)) =
        catalog().lookup_resolved(resolve_display_locale(locale), message)
    {
        return (text.to_owned(), resolved);
    }
    for template in [IMPORT_STOPPED_BY_LARGE_NOTE, IMPORT_STOPPED_BY_NESTED_NOTE] {
        if let Some(file) = template
            .strip_prefix("{file}")
            .and_then(|advice| message.strip_suffix(advice))
        {
            return tf_resolved_for(locale, template, &[("file", file)]);
        }
    }
    if let Some(reason) = message.strip_prefix("Unsupported: ") {
        return service_error_for(
            locale,
            &desktop_runtime::ServiceError::Unsupported(reason.into()),
        );
    }
    if let Some((template, slots)) = match_template(message) {
        let template = DETAIL_HIDDEN
            .iter()
            .find_map(|(full, shown)| (*full == template).then_some(*shown))
            .unwrap_or(template);
        let resolved = t_resolved_for(locale, template).locale;
        let values: Vec<Cow<str>> = slots
            .iter()
            .map(|(name, value)| match *name {
                "message" if value.len() < message.len() => {
                    message_resolved_for(resolved, value).0.into()
                }
                _ => Cow::Borrowed(*value),
            })
            .collect();
        let args: Vec<(&str, &str)> = slots
            .iter()
            .zip(&values)
            .map(|((name, _), value)| (*name, value.as_ref()))
            .collect();
        return tf_resolved_for(resolved, template, &args);
    }
    (message.to_owned(), SOURCE_LOCALE)
}

type Slots<'a> = Vec<(&'static str, &'a str)>;

fn match_template(message: &str) -> Option<(&'static str, Slots<'_>)> {
    let mut best: Option<(usize, &'static str, Slots<'_>)> = None;
    let mut unclear = false;
    for template in MESSAGE_TEMPLATES
        .iter()
        .chain(DETAIL_HIDDEN.iter().map(|(full, _)| full))
    {
        let tail = template
            .rsplit_once('}')
            .map_or(*template, |(_, tail)| tail);
        if !message.ends_with(tail) {
            continue;
        }
        let mut first = None;
        let found = capture_slots(template, message, &mut Vec::new(), &mut first);
        if found == 0 {
            continue;
        }
        let literal: usize = template
            .split('{')
            .map(|part| part.split_once('}').map_or(part, |(_, rest)| rest).len())
            .sum();
        match &best {
            Some((longest, ..)) if *longest > literal => continue,
            Some((longest, ..)) if *longest == literal => {
                unclear = true;
                continue;
            }
            _ => {}
        }
        unclear = found > 1;
        best = Some((literal, *template, first.unwrap_or_default()));
    }
    best.filter(|_| !unclear)
        .map(|(_, template, slots)| (template, slots))
}

fn capture_slots<'a>(
    template: &'static str,
    message: &'a str,
    slots: &mut Slots<'a>,
    first: &mut Option<Slots<'a>>,
) -> usize {
    let Some((literal, rest)) = template.split_once('{') else {
        if template != message {
            return 0;
        }
        first.get_or_insert_with(|| slots.clone());
        return 1;
    };
    let (Some(message), Some((name, template))) =
        (message.strip_prefix(literal), rest.split_once('}'))
    else {
        return 0;
    };
    if let Some(value) = slots
        .iter()
        .find_map(|(seen, value)| (*seen == name).then_some(*value))
    {
        return message
            .strip_prefix(value)
            .map_or(0, |message| capture_slots(template, message, slots, first));
    }
    let numeric = matches!(
        name,
        "status" | "step" | "created" | "count" | "max" | "seconds"
    );
    let next = template
        .split_once('{')
        .map_or(template, |(literal, _)| literal);
    let mut from = 0;
    let ends = std::iter::from_fn(|| {
        if next.len() == template.len() {
            if from > message.len() {
                return None;
            }
            from = message.len() + 1;
            return message.strip_suffix(template).map(str::len);
        }
        if next.is_empty() || from > message.len() {
            return None;
        }
        let end = from + message[from..].find(next)?;
        from = end + message[end..].chars().next().map_or(1, char::len_utf8);
        Some(end)
    });
    let mut found = 0;
    for end in ends {
        let (value, message) = message.split_at(end);
        if numeric && (value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit())) {
            continue;
        }
        slots.push((name, value));
        found += capture_slots(template, message, slots, first);
        slots.pop();
        if found > 1 {
            break;
        }
    }
    found
}

const ACTION_REASONS: &[&str] = &[
    crate::workspace::folders::NAME_TAKEN,
    crate::workspace::folders::RECORDING,
    crate::workspace::folders::FILE_TOO_LARGE,
    "Choose an existing folder",
    "Document is read-only",
    "Finish composition before restoring.",
    "Something was changed or deleted in the meantime. Check it, then try again.",
    "The note changed while restoring. Try again.",
    "The note is still loading.",
    "This note has no folder on this device.",
    "This note is unavailable",
    "This note is unavailable.",
];

fn is_storage_full(message: &str) -> bool {
    message.contains("database or disk is full")
        || message.ends_with(if cfg!(windows) {
            "(os error 112)"
        } else {
            "(os error 28)"
        })
}

fn is_storage_denied(message: &str) -> bool {
    let codes: &[&str] = if cfg!(windows) {
        &["(os error 5)", "(os error 19)"]
    } else {
        &["(os error 1)", "(os error 13)", "(os error 30)"]
    };
    message.contains("attempt to write a readonly database")
        || codes.iter().any(|code| message.ends_with(code))
}

pub fn action_error(error: &desktop_runtime::ServiceError, cx: &App) -> (String, &'static str) {
    action_error_or(error, "Something went wrong. Try again.", cx)
}

pub fn action_error_or(
    error: &desktop_runtime::ServiceError,
    fallback: &'static str,
    cx: &App,
) -> (String, &'static str) {
    use desktop_runtime::ServiceError;
    let message = match error {
        ServiceError::Unsupported(_) => return service_error(error, cx),
        ServiceError::Busy | ServiceError::Cancelled | ServiceError::NotStarted(_) => fallback,
        ServiceError::Closed => {
            "Something went wrong. Copy any unsaved text, then restart Anarlog."
        }
        ServiceError::Conflict => {
            "Something was changed or deleted in the meantime. Check it, then try again."
        }
        ServiceError::Failed(message) if is_storage_full(message) => {
            "Your disk is full. Free up some space, then try again."
        }
        ServiceError::Failed(message) if is_storage_denied(message) => {
            "Anarlog can't use its data folder. Check the folder's permissions, then try again."
        }
        ServiceError::Failed(message)
            if message.starts_with(crate::workspace::calendar::UNREADABLE_EVENT) =>
        {
            "Anarlog can't read this event. Create a new note instead."
        }
        ServiceError::Failed(message) => ACTION_REASONS
            .iter()
            .copied()
            .find(|reason| *reason == message.as_ref())
            .unwrap_or(fallback),
    };
    tf_resolved(message, &[], cx)
}

pub(crate) const UNSAVED_TEXT: &str =
    "What you typed isn't saved yet. Copy it before you close Anarlog.";

pub fn unsaved_text_error(
    error: &desktop_runtime::ServiceError,
    cx: &App,
) -> (String, &'static str) {
    if matches!(error, desktop_runtime::ServiceError::Closed) {
        return action_error(error, cx);
    }
    with_reason(error, UNSAVED_TEXT, cx)
}

pub(crate) const NESTED_TOO_DEEPLY: &str =
    "Nothing changed because that would be nested too deeply. Use fewer levels, then try again.";

const DETACHED_TEXT: &str =
    "What you typed isn't saved yet. Copy and paste it somewhere else before closing Anarlog.";

pub fn detached_text_error(
    error: &desktop_runtime::ServiceError,
    cx: &App,
) -> (String, &'static str) {
    with_reason(error, DETACHED_TEXT, cx)
}

pub(crate) fn with_reason(
    error: &desktop_runtime::ServiceError,
    advice: &'static str,
    cx: &App,
) -> (String, &'static str) {
    use desktop_runtime::ServiceError;
    let shown = t_resolved(advice, cx);
    if matches!(error, ServiceError::Conflict | ServiceError::Closed) {
        return (shown.text.to_owned(), shown.locale);
    }
    let (reason, locale) = action_error_or(error, advice, cx);
    if reason == shown.text {
        (reason, locale)
    } else {
        (format!("{reason} {}", shown.text), shown.locale)
    }
}

pub fn save_error(
    error: &desktop_runtime::ServiceError,
    unsaved_text: bool,
    cx: &App,
) -> (String, &'static str) {
    let (reason, locale) = action_error(error, cx);
    if !unsaved_text {
        return (reason, locale);
    }
    let (advice, locale) = unsaved_text_error(error, cx);
    if matches!(error, desktop_runtime::ServiceError::Conflict) {
        (format!("{reason} {advice}"), locale)
    } else {
        (advice, locale)
    }
}

pub fn quit_save_error(
    error: desktop_runtime::ServiceError,
    unsaved_text: bool,
    cx: &App,
) -> desktop_runtime::ServiceError {
    use desktop_runtime::ServiceError;
    if matches!(error, ServiceError::Conflict) {
        return error;
    }
    let (message, _) = if unsaved_text {
        unsaved_text_error(&error, cx)
    } else {
        action_error(&error, cx)
    };
    ServiceError::Failed(message.into())
}

pub fn message_resolved(message: &str, cx: &App) -> (String, &'static str) {
    message_resolved_for(current_locale(cx), message)
}

pub fn service_error(error: &desktop_runtime::ServiceError, cx: &App) -> (String, &'static str) {
    service_error_for(current_locale(cx), error)
}

fn format_template(template: &str, args: &[(&str, &str)], locale: &str) -> String {
    if !template.contains('{') {
        return template.to_owned();
    }
    let mut out = String::with_capacity(template.len());
    write_template(&mut out, template, args, locale, None);
    out
}

fn write_template(
    out: &mut String,
    template: &str,
    args: &[(&str, &str)],
    locale: &str,
    count: Option<&str>,
) {
    let specials: &[char] = if count.is_some() {
        &['{', '}', '#']
    } else {
        &['{', '}']
    };
    let mut rest = template;
    while !rest.is_empty() {
        if rest.starts_with("{{") {
            out.push_str("{{");
            rest = &rest[2..];
            continue;
        }
        if rest.starts_with("}}") {
            out.push_str("}}");
            rest = &rest[2..];
            continue;
        }
        if let Some(count) = count
            && let Some(after_pound) = rest.strip_prefix('#')
        {
            out.push_str(count);
            rest = after_pound;
            continue;
        }
        if let Some(after_open) = rest.strip_prefix('{') {
            if let Some((block, after_block)) = PluralBlock::parse(after_open) {
                let value = args
                    .iter()
                    .find(|(candidate, _)| *candidate == block.arg)
                    .map(|(_, value)| *value);
                let body = block.select(value, locale);
                let unfilled;
                let count = match value {
                    Some(value) => value,
                    None => {
                        unfilled = format!("{{{}}}", block.arg);
                        &unfilled
                    }
                };
                write_template(out, body, args, locale, Some(count));
                rest = after_block;
                continue;
            }
            let mut end = None;
            for (offset, ch) in after_open.char_indices() {
                if ch == '}' {
                    end = Some(offset);
                    break;
                }
                if ch == '{' {
                    break;
                }
            }
            if let Some(close_offset) = end {
                let key = &after_open[..close_offset];
                if let Some((_, value)) = args.iter().find(|(candidate, _)| *candidate == key) {
                    out.push_str(value);
                    rest = &after_open[close_offset + 1..];
                    continue;
                }
            }
            out.push('{');
            rest = after_open;
            continue;
        }
        let next_special = rest.find(specials).unwrap_or(rest.len());
        if next_special == 0 {
            let mut chars = rest.chars();
            if let Some(ch) = chars.next() {
                out.push(ch);
                rest = chars.as_str();
            }
        } else {
            out.push_str(&rest[..next_special]);
            rest = &rest[next_special..];
        }
    }
}

const PLURAL_RULE_ALIASES: &[(&str, &str)] = &[
    ("ff", "hy"),
    ("lg", "xh"),
    ("ln", "ak"),
    ("mg", "ak"),
    ("ny", "xh"),
    ("sn", "xh"),
    ("tl", "fil"),
    ("yi", "de"),
];

thread_local! {
    static PLURAL_RULES: [OnceCell<Option<PluralRules>>; SUPPORTED_DISPLAY_LOCALES.len()] =
        const { [const { OnceCell::new() }; SUPPORTED_DISPLAY_LOCALES.len()] };
}

fn plural_category(locale: &str, count: i64) -> Option<PluralCategory> {
    let index = SUPPORTED_DISPLAY_LOCALES
        .binary_search(&locale)
        .unwrap_or(EN_LOCALE_INDEX);
    PLURAL_RULES.with(|rules| {
        rules[index]
            .get_or_init(|| {
                let code = SUPPORTED_DISPLAY_LOCALES[index];
                let code = PLURAL_RULE_ALIASES
                    .iter()
                    .find(|(from, _)| *from == code)
                    .map_or(code, |(_, to)| *to);
                let locale: icu_locale_core::Locale = code.parse().ok()?;
                PluralRules::try_new_cardinal((&locale).into()).ok()
            })
            .as_ref()
            .map(|rules| rules.category_for(count))
    })
}

fn plural_category_key(category: PluralCategory) -> &'static str {
    match category {
        PluralCategory::Zero => "zero",
        PluralCategory::One => "one",
        PluralCategory::Two => "two",
        PluralCategory::Few => "few",
        PluralCategory::Many => "many",
        PluralCategory::Other => "other",
    }
}

struct PluralBlock<'a> {
    arg: &'a str,
    branches: Vec<(&'a str, &'a str)>,
}

impl<'a> PluralBlock<'a> {
    fn parse(after_open: &'a str) -> Option<(Self, &'a str)> {
        let (arg, rest) = after_open.split_once(',')?;
        let arg = arg.trim();
        if arg.is_empty()
            || !arg
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return None;
        }
        let mut rest = rest
            .trim_start()
            .strip_prefix("plural")?
            .trim_start()
            .strip_prefix(',')?;
        let mut branches = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix('}') {
                let block = Self { arg, branches };
                return block
                    .branches
                    .iter()
                    .any(|(key, _)| *key == "other")
                    .then_some((block, after));
            }
            let key_end = rest.find(|ch: char| ch.is_whitespace() || ch == '{')?;
            let key = &rest[..key_end];
            let valid_key = match key.strip_prefix('=') {
                Some(exact) => !exact.is_empty() && exact.bytes().all(|byte| byte.is_ascii_digit()),
                None => matches!(key, "zero" | "one" | "two" | "few" | "many" | "other"),
            };
            if !valid_key {
                return None;
            }
            let body = rest[key_end..].trim_start().strip_prefix('{')?;
            let mut depth = 1usize;
            let close = body.char_indices().find_map(|(offset, ch)| {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(offset);
                        }
                    }
                    _ => {}
                }
                None
            })?;
            branches.push((key, &body[..close]));
            rest = &body[close + 1..];
        }
    }

    fn select(&self, value: Option<&str>, locale: &str) -> &'a str {
        let count = value.and_then(|value| value.trim().parse::<i64>().ok());
        let branch = |wanted: &str| {
            self.branches
                .iter()
                .find(|(key, _)| *key == wanted)
                .map(|(_, body)| *body)
        };
        let exact = count.and_then(|count| {
            self.branches.iter().find_map(|(key, body)| {
                (key.strip_prefix('=')?.parse::<i64>().ok()? == count).then_some(*body)
            })
        });
        let category = || branch(plural_category_key(plural_category(locale, count?)?));
        exact
            .or_else(category)
            .or_else(|| branch("other"))
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RichSegment {
    Text(String),
    Tagged { index: usize, text: String },
}

pub fn rich_segments(translated: &str) -> Vec<RichSegment> {
    let mut segments = Vec::new();
    let mut plain = String::new();
    let mut rest = translated;

    let flush_plain = |plain: &mut String, segments: &mut Vec<RichSegment>| {
        if !plain.is_empty() {
            segments.push(RichSegment::Text(std::mem::take(plain)));
        }
    };

    while !rest.is_empty() {
        if let Some(after_lt) = rest.strip_prefix('<')
            && let Some(gt) = after_lt.find('>')
        {
            let tag = &after_lt[..gt];
            if !tag.is_empty()
                && tag.bytes().all(|byte| byte.is_ascii_digit())
                && let Ok(index) = tag.parse::<usize>()
            {
                let close = format!("</{tag}>");
                let inner_start = &after_lt[gt + 1..];
                if let Some(close_offset) = inner_start.find(&close) {
                    flush_plain(&mut plain, &mut segments);
                    segments.push(RichSegment::Tagged {
                        index,
                        text: inner_start[..close_offset].to_owned(),
                    });
                    rest = &inner_start[close_offset + close.len()..];
                    continue;
                }
            }
        }
        let step = rest.chars().next().map_or(0, char::len_utf8);
        let next = rest[step..]
            .find('<')
            .map_or(rest.len(), |offset| step + offset);
        plain.push_str(&rest[..next]);
        rest = &rest[next..];
    }

    flush_plain(&mut plain, &mut segments);
    segments
}

pub fn locale_scope(
    id: impl Into<ElementId>,
    locale: &'static str,
    child: impl IntoElement,
) -> impl IntoElement {
    let locale = resolve_display_locale(locale);
    LocaleScopeElement {
        id: id.into(),
        locale,
        rtl: is_rtl(locale),
        child: child.into_any_element(),
    }
}

pub struct LocalizedRoot<V: 'static> {
    id: ElementId,
    inner: Entity<V>,
    _locale_subscription: Subscription,
}

impl<V: 'static> LocalizedRoot<V> {
    pub fn new(inner: Entity<V>, cx: &mut Context<Self>) -> Self {
        Self::with_id("window-locale-root", inner, cx)
    }

    pub fn with_id(id: impl Into<ElementId>, inner: Entity<V>, cx: &mut Context<Self>) -> Self {
        let _locale_subscription = cx.observe_global::<LocaleState>(|_, cx| cx.notify());
        Self {
            id: id.into(),
            inner,
            _locale_subscription,
        }
    }

    pub fn inner(&self) -> &Entity<V> {
        &self.inner
    }
}

impl<V: Render + 'static> Render for LocalizedRoot<V> {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = current_locale(cx);
        LocaleScopeElement {
            id: self.id.clone(),
            locale,
            rtl: is_rtl(locale),
            child: self.inner.clone().into_any_element(),
        }
    }
}

struct LocaleScopeElement {
    id: ElementId,
    locale: &'static str,
    rtl: bool,
    child: AnyElement,
}

impl Element for LocaleScopeElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        Some(accesskit::Role::GenericContainer)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_language(self.locale);
        node.set_text_direction(if self.rtl {
            accesskit::TextDirection::RightToLeft
        } else {
            accesskit::TextDirection::LeftToRight
        });
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn plural_shape(template: &str) -> Result<(BTreeSet<String>, Vec<PluralBlock<'_>>), String> {
        let malformed = || Err(format!("malformed plural message {template:?}"));
        let is_name = |name: &str| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        };
        let mut args = BTreeSet::new();
        let mut blocks = Vec::new();
        let mut pending = vec![template];
        while let Some(text) = pending.pop() {
            let mut rest = text;
            while let Some(index) = rest.find(['{', '}']) {
                let brace = &rest[index..=index];
                let after = &rest[index + 1..];
                if let Some(after_pair) = after.strip_prefix(brace) {
                    rest = after_pair;
                    continue;
                }
                if brace == "}" {
                    return malformed();
                }
                if let Some((block, after_block)) = PluralBlock::parse(after) {
                    args.insert(block.arg.to_owned());
                    pending.extend(block.branches.iter().map(|(_, body)| *body));
                    blocks.push(block);
                    rest = after_block;
                    continue;
                }
                match (after.find('}'), after.find('{')) {
                    (Some(close), nested) if nested.is_none_or(|nested| nested > close) => {
                        if is_name(&after[..close]) {
                            args.insert(after[..close].to_owned());
                        }
                        rest = &after[close + 1..];
                    }
                    (None, None) => rest = after,
                    _ => return malformed(),
                }
            }
        }
        Ok((args, blocks))
    }

    #[test]
    fn plural_messages_select_the_cldr_category_of_the_template_locale() {
        let template = "{n, plural, zero {zero #} one {one #} two {two #} few {few #} many {many #} other {other #}}";
        let cases: &[(&str, &[(&str, &str)])] = &[
            (
                "en",
                &[
                    ("0", "other"),
                    ("1", "one"),
                    ("2", "other"),
                    ("21", "other"),
                ],
            ),
            (
                "ru",
                &[
                    ("1", "one"),
                    ("21", "one"),
                    ("101", "one"),
                    ("2", "few"),
                    ("22", "few"),
                    ("102", "few"),
                    ("0", "many"),
                    ("5", "many"),
                    ("11", "many"),
                    ("25", "many"),
                    ("100", "many"),
                ],
            ),
            (
                "ar",
                &[
                    ("0", "zero"),
                    ("1", "one"),
                    ("2", "two"),
                    ("3", "few"),
                    ("10", "few"),
                    ("11", "many"),
                    ("25", "many"),
                    ("99", "many"),
                    ("100", "other"),
                    ("102", "other"),
                ],
            ),
            ("ko", &[("0", "other"), ("1", "other"), ("2", "other")]),
            ("vi", &[("0", "one"), ("1", "one"), ("2", "other")]),
            ("tl", &[("1", "one"), ("4", "other"), ("5", "one")]),
            ("ff", &[("0", "one"), ("1", "one"), ("2", "other")]),
            ("ln", &[("0", "one"), ("1", "one"), ("2", "other")]),
            ("mg", &[("0", "one"), ("1", "one"), ("2", "other")]),
            ("lg", &[("0", "other"), ("1", "one"), ("2", "other")]),
            ("ny", &[("0", "other"), ("1", "one"), ("2", "other")]),
            ("sn", &[("0", "other"), ("1", "one"), ("2", "other")]),
            ("yi", &[("0", "other"), ("1", "one"), ("2", "other")]),
            ("la", &[("1", "other")]),
        ];
        for &(locale, samples) in cases {
            for &(count, category) in samples {
                assert_eq!(
                    format_template(template, &[("n", count)], locale),
                    format!("{category} {count}"),
                    "{locale} {count}"
                );
            }
        }
    }

    #[test]
    fn plural_messages_keep_the_flat_placeholder_contract() {
        let deleted = "{count, plural, =0 {Nothing deleted} one {# note deleted from <0>{folder}</0>} other {# notes deleted from <0>{folder}</0>}}";
        let format = |count: &str| {
            format_template(
                deleted,
                &[("count", count), ("folder", "Q#4 {count}")],
                "en",
            )
        };
        assert_eq!(format("0"), "Nothing deleted");
        assert_eq!(format("1"), "1 note deleted from <0>Q#4 {count}</0>");
        assert_eq!(format("3"), "3 notes deleted from <0>Q#4 {count}</0>");
        assert_eq!(format("many"), "many notes deleted from <0>Q#4 {count}</0>");
        assert_eq!(
            format_template(deleted, &[("folder", "Inbox")], "en"),
            "{count} notes deleted from <0>Inbox</0>"
        );

        assert_eq!(
            format_template(
                "Ignore {app} and {others, plural, one {# other app} other {# other apps}}? #1",
                &[("app", "Zoom"), ("others", "1")],
                "en"
            ),
            "Ignore Zoom and 1 other app? #1"
        );
        assert_eq!(
            format_template("{count}개 삭제됨", &[("count", "3")], "ko"),
            "3개 삭제됨"
        );

        let missing_other = "{count, plural, one {# note}}";
        assert_eq!(
            format_template(missing_other, &[("count", "1")], "en"),
            missing_other
        );
        let jinja = "{{ count }} {% if count, plural %}";
        assert_eq!(format_template(jinja, &[("count", "1")], "en"), jinja);
    }

    #[test]
    fn plural_messages_use_english_rules_when_the_template_falls_back_to_english() {
        let template = "{n, plural, one {one} two {two} few {few} other {other}}";
        assert_eq!(
            tf_resolved_for("ar", template, &[("n", "2")]),
            ("other".into(), "en")
        );
        assert_eq!(tf_for("en", template, &[("n", "1")]), "one");
    }

    #[test]
    fn bundled_plural_messages_cover_every_category_their_locale_reaches() {
        for broken in [
            "{count, plural, one {# note}}",
            "{count, Plural, one {{count} note} other {{count} notes}}",
            "{count, plural, one {# note} other {# notes}} =0 {Nothing deleted}}",
        ] {
            assert!(plural_shape(broken).is_err(), "{broken}");
        }
        assert!(plural_shape("{{ count }} {% if count, plural %} {plural}").is_ok());

        let bundled = catalog();
        let mut failures = Vec::new();
        for locale_catalog in &bundled.locales {
            let locale = locale_catalog.code.as_str();
            let reached: BTreeSet<&str> = (0..=1000)
                .map(|count| {
                    plural_category_key(
                        plural_category(locale, count).expect("plural rules for bundled locale"),
                    )
                })
                .collect();
            for (msgid_index, text) in &locale_catalog.entries {
                let msgid = bundled.msgids[*msgid_index as usize].as_str();
                if !text.contains("plural") && !msgid.contains("plural") {
                    continue;
                }
                let (text_args, blocks) = match plural_shape(text) {
                    Ok(shape) => shape,
                    Err(error) => {
                        failures.push(format!("{locale}: {error}"));
                        continue;
                    }
                };
                match plural_shape(msgid) {
                    Ok((msgid_args, _)) if msgid_args != text_args => failures.push(format!(
                        "{locale}: {text:?} uses {text_args:?}, msgid {msgid:?} uses {msgid_args:?}"
                    )),
                    Err(error) => failures.push(format!("{locale}: {error}")),
                    Ok(_) => {}
                }
                for block in blocks {
                    let missing: Vec<_> = reached
                        .iter()
                        .filter(|category| !block.branches.iter().any(|(key, _)| key == *category))
                        .collect();
                    if !missing.is_empty() {
                        failures.push(format!("{locale}: {text:?} has no {missing:?} branch"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn bundled_catalogs_cover_supported_locales_and_key_translations() {
        let bundled = catalog();
        assert!(!bundled.msgids.is_empty());
        assert_eq!(SUPPORTED_DISPLAY_LOCALES[EN_LOCALE_INDEX], SOURCE_LOCALE);
        for &locale in SUPPORTED_DISPLAY_LOCALES {
            assert!(
                bundled
                    .locales
                    .binary_search_by(|candidate| candidate.code.as_str().cmp(locale))
                    .is_ok(),
                "missing bundled catalog for supported locale {locale}"
            );
        }
        assert_eq!(loaded_locale_count(), SUPPORTED_DISPLAY_LOCALES.len());
        assert!(catalog_msgid_count() > 0);
        assert_eq!(t_for("ko", "File"), "파일");
    }

    #[test]
    fn labels_match_in_the_case_rules_of_turkish_and_azerbaijani() {
        for (query, label, locale, found) in [
            ("izinler", "İzinler", "tr", true),
            ("TAKVİM", "Takvim", "tr", true),
            ("KİŞİLER", "Kişiler", "tr-TR", true),
            ("DIŞA AKTAR", "Markdown olarak dışa aktar", "tr", true),
            ("icazələr", "İcazələr", "az", true),
            ("QISAYOLLAR", "Qısayollar", "az", true),
            ("IMPORTS", "Imports", "az", true),
            ("imports", "Imports", "tr", true),
            ("varsayilan", "Varsayılan", "tr", false),
            ("izinler", "İzinler", "de", false),
        ] {
            assert_eq!(
                label_contains(label, query, locale),
                found,
                "{query} in {locale}"
            );
        }
    }

    #[test]
    fn resolve_display_locale_matches_desktop_locales_ts() {
        assert_eq!(resolve_display_locale("fil-PH"), "tl");
        assert_eq!(resolve_display_locale("fil"), "tl");
        assert_eq!(resolve_display_locale("tl-PH"), "tl");
        assert_eq!(resolve_display_locale("ko-KR"), "ko");
        assert_eq!(resolve_display_locale("ko_KR"), "ko");
        assert_eq!(resolve_display_locale("pt-BR"), "pt");
        assert_eq!(resolve_display_locale("zh-Hans"), "zh");
        assert_eq!(resolve_display_locale("zh-Hant"), "zh");
        assert_eq!(resolve_display_locale("zh-Hans-CN"), "zh");
        assert_eq!(resolve_display_locale("iw-IL"), "he");
        assert_eq!(resolve_display_locale("in-ID"), "id");
        assert_eq!(resolve_display_locale("bho-IN"), "en");
        assert_eq!(resolve_display_locale("eo"), "en");
        assert_eq!(resolve_display_locale("not a locale"), "en");
        assert_eq!(resolve_display_locale(""), "en");
        assert_eq!(resolve_display_locale("EN-us"), "en");
        assert_eq!(resolve_display_locale("en-"), "en");
    }

    #[test]
    fn lookup_respects_en_override_translations_and_fallback() {
        let override_msgid = "Notes stay in All notes. Materials in this folder will be deleted.";
        let override_expected = "Notes stay in All notes. This folder, its nested folders, and all their materials will be deleted.";
        assert_eq!(t_for("en", override_msgid), override_expected);
        assert_eq!(
            t_for("ko", override_msgid),
            "노트는 ‘모든 노트’에 그대로 남아요. 이 폴더와 하위 폴더, 그 안의 모든 자료가 삭제돼요."
        );

        assert_eq!(t_for("ko", "Main language"), "기본 언어");
        assert_eq!(t_for("ko-KR", "Language & Region"), "언어 및 지역");
        assert_eq!(
            t_for("ko", "Start Anarlog at login"),
            "로그인 시 Anarlog 시작"
        );
        assert_eq!(t_for("es", "Copied"), "Copiado");
        assert_eq!(t_for("es-MX", "Add language"), "Añadir idioma");
        assert_eq!(t_for("ja", "Language & Region"), "言語と地域");
        assert_eq!(t_for("ja-JP", "Add language"), "言語を追加");

        assert_eq!(t_for("ko", "General"), "일반");
        assert_eq!(t_for("ko", "Nonexistent key"), "Nonexistent key");

        assert_eq!(
            t_resolved_for("ko", "Main language"),
            LocalizedText {
                text: "기본 언어",
                locale: "ko",
            }
        );
        assert_eq!(
            t_resolved_for("fr", "Notifications"),
            LocalizedText {
                text: "Notifications",
                locale: "fr",
            }
        );
        assert_eq!(
            t_resolved_for("ko", "Nonexistent key"),
            LocalizedText::english("Nonexistent key")
        );
        assert_eq!(
            tf_resolved_for("ko", "Invite {slot}", &[("slot", "2")]),
            ("초대권 2".into(), "ko")
        );
        assert_eq!(
            tf_resolved_for("ko", "Remove {0}", &[("0", "Korean")]),
            ("Korean 제거".into(), "ko")
        );
        assert_eq!(
            tf_resolved_for("ko", "Nonexistent {0}", &[("0", "Korean")]),
            ("Nonexistent Korean".into(), "en")
        );
    }

    #[test]
    fn capitals_follow_the_language_the_label_is_shown_in() {
        for (locale, text, capitals) in [
            ("tr", "Kitaplık", "KİTAPLIK"),
            ("az", "İştirakçılar", "İŞTİRAKÇILAR"),
            ("en", "Library", "LIBRARY"),
            ("de", "Bibliothek", "BIBLIOTHEK"),
            ("el", "Βιβλιοθήκη", "ΒΙΒΛΙΟΘΗΚΗ"),
            ("el", "Όλες οι σημειώσεις", "ΟΛΕΣ ΟΙ ΣΗΜΕΙΩΣΕΙΣ"),
            ("el", "Μοντέλα AI", "ΜΟΝΤΕΛΑ AI"),
            ("el", "Προϊόντα", "ΠΡΟΪΟΝΤΑ"),
            ("el", "Μάιος", "ΜΑΪΟΣ"),
            ("el", "Άυλα", "ΑΫΛΑ"),
            ("el", "Φάκελοι ή άτομα", "ΦΑΚΕΛΟΙ Ή ΑΤΟΜΑ"),
        ] {
            assert_eq!(LocalizedText { text, locale }.to_uppercase(), capitals);
        }
    }

    #[test]
    fn lookup_falls_back_to_english_when_a_locale_lacks_a_translation() {
        let catalog: &'static Catalog = Box::leak(Box::new(Catalog {
            msgids: vec!["Hello".into(), "Override".into(), "Plain".into()],
            locales: vec![
                LocaleCatalog {
                    code: "en".into(),
                    entries: vec![(1, "Overridden".into())],
                },
                LocaleCatalog {
                    code: "ko".into(),
                    entries: vec![(0, "안녕".into())],
                },
            ],
            en_index: 0,
        }));
        assert_eq!(catalog.lookup_resolved("ko", "Hello"), Some(("안녕", "ko")));
        assert_eq!(
            catalog.lookup_resolved("ko", "Override"),
            Some(("Overridden", "en"))
        );
        assert_eq!(catalog.lookup_resolved("ko", "Plain"), None);
        assert_eq!(catalog.lookup_resolved("ko", "Missing"), None);
    }

    #[test]
    fn tf_substitutes_named_args_in_a_single_pass_preserving_jinja2() {
        let jinja = "Template content with Jinja2: {{ variable }}, {% if condition %}";
        assert_eq!(tf_for("en", jinja, &[]), jinja);
        assert_eq!(
            tf_for(
                "en",
                jinja,
                &[("variable", "REPLACED"), ("condition", "NO")]
            ),
            jinja
        );

        assert_eq!(tf_for("ko", "Invite {slot}", &[("slot", "2")]), "초대권 2");

        assert_eq!(
            tf_for(
                "en",
                "{count} of {total} collected",
                &[("count", "{total}"), ("total", "10")]
            ),
            "{total} of 10 collected"
        );

        assert_eq!(
            tf_for("en", "{count} of {total} collected", &[("count", "3")]),
            "3 of {total} collected"
        );
    }

    #[test]
    fn rich_segments_parses_plan_label_and_edge_cases() {
        let rendered = tf_for(
            "en",
            "You're on the <0>{planLabel}</0> plan",
            &[("planLabel", "Pro")],
        );
        assert_eq!(
            rich_segments(&rendered),
            vec![
                RichSegment::Text("You're on the ".into()),
                RichSegment::Tagged {
                    index: 0,
                    text: "Pro".into(),
                },
                RichSegment::Text(" plan".into()),
            ]
        );
        assert_eq!(
            rich_segments("<0>First</0><1>Second</1>"),
            vec![
                RichSegment::Tagged {
                    index: 0,
                    text: "First".into(),
                },
                RichSegment::Tagged {
                    index: 1,
                    text: "Second".into(),
                },
            ]
        );
        assert_eq!(
            rich_segments("Unclosed <0>tag stays plain"),
            vec![RichSegment::Text("Unclosed <0>tag stays plain".into())]
        );
        assert!(rich_segments("").is_empty());
    }

    #[test]
    fn rich_segments_handles_multibyte_utf8_text_without_panicking() {
        assert_eq!(
            rich_segments("기본 <0>언어</0>"),
            vec![
                RichSegment::Text("기본 ".into()),
                RichSegment::Tagged {
                    index: 0,
                    text: "언어".into(),
                },
            ]
        );
        assert_eq!(
            rich_segments("한글"),
            vec![RichSegment::Text("한글".into())]
        );
        assert_eq!(
            rich_segments("한<0>글"),
            vec![RichSegment::Text("한<0>글".into())]
        );
    }

    #[gpui::test]
    fn action_errors_keep_only_reasons_a_person_can_act_on(cx: &mut gpui::TestAppContext) {
        use desktop_runtime::ServiceError;
        let code = |unix: &'static str, windows: &'static str| {
            if cfg!(windows) { windows } else { unix }
        };
        for (raw, shown) in [
            (
                "error returned from database: (code: 13) database or disk is full",
                "Your disk is full. Free up some space, then try again.",
            ),
            (
                code(
                    "No space left on device (os error 28)",
                    "There is not enough space on the disk. (os error 112)",
                ),
                "Your disk is full. Free up some space, then try again.",
            ),
            (
                code(
                    "Permission denied (os error 13)",
                    "Access is denied. (os error 5)",
                ),
                "Anarlog can't use its data folder. Check the folder's permissions, then try again.",
            ),
            (
                "error returned from database: (code: 8) attempt to write a readonly database",
                "Anarlog can't use its data folder. Check the folder's permissions, then try again.",
            ),
            ("Choose an existing folder", "Choose an existing folder"),
            (
                "error returned from database: (code: 1) no such table: sessions",
                "Something went wrong. Try again.",
            ),
        ] {
            let error = ServiceError::Failed(raw.into());
            assert_eq!(cx.update(|cx| action_error(&error, cx).0), shown, "{raw}");
        }
    }

    #[test]
    fn service_errors_render_in_the_selected_locale_and_keep_raw_details() {
        use desktop_runtime::ServiceError;
        let known = ServiceError::Failed("This note is already recording.".into());
        let translated = t_resolved_for("ko", "This note is already recording.");
        assert_eq!(translated.locale, "ko");
        assert_ne!(translated.text, "This note is already recording.");
        assert_eq!(
            service_error_for("ko", &known),
            (translated.text.to_owned(), "ko")
        );
        assert_eq!(
            service_error_for("en", &known),
            ("This note is already recording.".to_owned(), "en")
        );
        for (message, expected) in [
            (
                "Provider returned HTTP 400.",
                "제공업체에서 오류를 반환했어요(HTTP 400).",
            ),
            (
                "Provider returned HTTP 401. Reconnect ChatGPT in Settings → Intelligence.",
                "제공업체에서 오류를 반환했어요(HTTP 401). 설정 → AI에서 ChatGPT에 다시 연결하세요.",
            ),
        ] {
            let error = ServiceError::Failed(message.into());
            assert_eq!(service_error_for("ko", &error), (expected.to_owned(), "ko"));
            assert_eq!(service_error_for("en", &error).0, message);
        }
        let raw = ServiceError::Failed("provider error: HTTP 502".into());
        assert_eq!(
            service_error_for("ko", &raw),
            ("provider error: HTTP 502".to_owned(), "en")
        );
        assert_eq!(
            service_error_for("en", &ServiceError::Conflict).0,
            ServiceError::Conflict.to_string()
        );
        let unsupported = ServiceError::Unsupported("provider error: HTTP 502".into());
        assert_eq!(
            service_error_for("ko", &unsupported),
            tf_resolved_for(
                "ko",
                "Unsupported: {reason}",
                &[("reason", "provider error: HTTP 502")]
            )
        );
        assert_eq!(
            service_error_for("en", &unsupported),
            (unsupported.to_string(), "en")
        );
    }

    #[test]
    fn provider_failures_are_translated_without_the_text_the_provider_sent() {
        use serde_json::json;

        use crate::meeting::{
            litellm,
            subscription::{chatgpt_plan::request_error, reauth_error_message},
        };
        let expired = "Your Claude subscription session expired. Reconnect Claude in Settings → Intelligence.";
        let unsupported = json!({"error": {
            "code": "subscription_sharing_unsupported_capability",
            "param": "PROVIDER TEXT",
        }});
        let limit = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded"}});
        let refresh_failed = format!(
            "Grok subscription refresh failed ({}). Try again.",
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        );
        for (message, english, kept) in [
            (litellm::http_failure(418, None), None, "HTTP 418"),
            (litellm::http_failure(503, None), None, "HTTP 503"),
            (request_error(418, &json!({})).to_string(), None, "HTTP 418"),
            (
                request_error(429, &limit).to_string(),
                None,
                "https://chatgpt.com/settings/usage",
            ),
            (
                request_error(400, &unsupported).to_string(),
                Some("ChatGPT plan usage doesn't support this request."),
                "ChatGPT",
            ),
            (reauth_error_message("claude", None), None, "Claude"),
            (
                reauth_error_message("claude", Some("PROVIDER TEXT")),
                Some(expired),
                "Claude",
            ),
            (
                refresh_failed,
                Some("Grok subscription refresh failed (HTTP 503). Try again."),
                "HTTP 503",
            ),
            (
                "Google Antigravity ended the reply without finishing it (PROVIDER TEXT)."
                    .to_owned(),
                Some("Google Antigravity ended the reply without finishing it."),
                "Google Antigravity",
            ),
        ] {
            let english = english.unwrap_or(&message);
            assert_eq!(message_resolved_for("en", &message).0, english);
            let (text, locale) = message_resolved_for("ko", &message);
            assert_eq!(locale, "ko", "{message}");
            assert_ne!(text, english);
            assert!(text.contains(kept), "{text}");
            assert!(!text.contains("PROVIDER TEXT"), "{text}");
        }
    }

    #[test]
    fn templated_messages_keep_their_technical_payload() {
        let fill = |template: &'static str, value: &str| {
            let names: Vec<&str> = template
                .split('{')
                .skip(1)
                .filter_map(|part| part.split_once('}').map(|(name, _)| name))
                .collect();
            let values: Vec<String> = names
                .iter()
                .map(|name| match *name {
                    "status" | "step" | "created" | "count" | "max" | "seconds" => "502".to_owned(),
                    _ => value.to_owned(),
                })
                .collect();
            let args: Vec<(&str, &str)> = names
                .iter()
                .zip(&values)
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            source_message(template, &args)
        };
        for template in MESSAGE_TEMPLATES {
            let message = fill(template, "/tmp/anarlog");
            assert_eq!(
                match_template(&message).map(|(matched, _)| matched),
                Some(*template),
                "{message}"
            );
            let payload = "dpkg: error processing {archive} (--configure)";
            let message = fill(template, payload);
            assert_eq!(message_resolved_for("en", &message).0, message);
            for locale in ["ko", "zh", "ru"] {
                let (text, _) = message_resolved_for(locale, &message);
                assert_eq!(text.contains(payload), message.contains(payload), "{text}");
            }
        }
        let foreign = "Could not register recording shortcut.";
        assert_eq!(
            message_resolved_for("ko", foreign),
            (foreign.to_owned(), "en")
        );
    }

    #[test]
    fn a_batch_timeout_keeps_its_provider_id_and_translates_only_the_sentence() {
        let emitted =
            crate::meeting::model::TranscriptionError::from(anlg_listener2_core::Error::from(
                anlg_listener2_core::BatchFailure::DirectRequestTimedOut {
                    provider: "openai".into(),
                    timeout_seconds: 600,
                },
            ))
            .error
            .to_string();
        assert_eq!(emitted, "openai transcription timed out after 600 seconds.");
        assert_eq!(
            match_template(&emitted),
            Some((
                "{provider} transcription timed out after {seconds} seconds.",
                vec![("provider", "openai"), ("seconds", "600")]
            ))
        );
        assert_eq!(message_resolved_for("en", &emitted).0, emitted);
    }

    #[test]
    fn template_slots_match_only_one_unambiguous_split() {
        let capture = |template: &'static str, message: &'static str| {
            let mut first = None;
            let found = capture_slots(template, message, &mut Vec::new(), &mut first);
            (found, first.filter(|_| found == 1).unwrap_or_default())
        };
        assert_eq!(
            capture(
                "{message} after creating {created} of {count} Linear issues",
                "Rate limited: retry later after creating 2 of 5 Linear issues"
            ),
            (
                1,
                vec![
                    ("message", "Rate limited: retry later"),
                    ("created", "2"),
                    ("count", "5")
                ]
            )
        );
        assert_eq!(capture("{created} of {count} done", "two of 5 done").0, 0);
        assert_eq!(
            capture(
                "Reconnect {provider} ({detail}). Reconnect {provider} now.",
                "Reconnect Notion (expired). Reconnect Notion now."
            ),
            (1, vec![("provider", "Notion"), ("detail", "expired")])
        );
        assert_eq!(
            capture(
                "Reconnect {provider} ({detail}). Reconnect {provider} now.",
                "Reconnect Notion (expired). Reconnect Linear now."
            )
            .0,
            0
        );
        assert_eq!(
            capture("Completed: {completed}.", "Completed: ."),
            (1, vec![("completed", "")])
        );
        assert_eq!(
            capture(
                "Could not copy the bundled CLI to {path}: {error}",
                "Could not copy the bundled CLI to /tmp/a: b: Permission denied"
            )
            .0,
            2
        );
        let stale = "The update failed to install: E: broken. Run `sudo apt update`, then try the update again.";
        assert_eq!(
            match_template(stale),
            Some((MESSAGE_TEMPLATES[0], vec![("reason", "E: broken.")]))
        );
        assert_eq!(
            match_template("The update failed to install: E: broken").map(|(template, _)| template),
            Some(UPDATE_INSTALL_FAILED)
        );
        assert_eq!(
            match_template(
                "ChatGPT didn't confirm your account. Try connecting again. Your current ChatGPT connection is unchanged."
            ),
            Some((
                "{message} Your current ChatGPT connection is unchanged.",
                vec![(
                    "message",
                    "ChatGPT didn't confirm your account. Try connecting again."
                )]
            ))
        );
        let ambiguous = source_message(
            CLI_COPY_FAILED,
            &[("path", "/tmp/a: b"), ("error", "Permission denied")],
        );
        assert_eq!(
            message_resolved_for("ko", &ambiguous),
            (ambiguous.clone(), SOURCE_LOCALE)
        );
        use desktop_runtime::ServiceError;
        let unsupported = ServiceError::Unsupported("Document format is read-only.".into());
        assert_eq!(
            message_resolved_for("ko", &unsupported.to_string()),
            service_error_for("ko", &unsupported)
        );
    }

    #[test]
    fn a_refused_import_is_translated_when_its_file_name_starts_like_another_error() {
        for file in [
            "Unsupported: notes.md",
            "You signed in with a different ChatGPT account than the one you picked, so nothing changed. Choose Use another account to add it. notes.md",
            "ChatGPT plan use wasn't allowed for Anarlog, so nothing was connected. Connect again and allow Anarlog to use your ChatGPT plan, or add an API key instead. notes.md",
        ] {
            for template in [IMPORT_STOPPED_BY_LARGE_NOTE, IMPORT_STOPPED_BY_NESTED_NOTE] {
                let args = [("file", file)];
                assert_eq!(
                    message_resolved_for("ko", &source_message(template, &args)),
                    (t_for("ko", template).replace("{file}", file), "ko")
                );
            }
        }
    }

    #[test]
    fn rtl_detection_handles_rtl_and_ltr_locales() {
        for rtl in ["ar", "ar-SA", "fa", "he", "iw-IL", "ps", "sd", "ur", "yi"] {
            assert!(is_rtl(rtl), "{rtl} should be RTL");
        }
        for ltr in ["en", "en-US", "ko", "ko-KR", "ja", "es", "ku", "zh-Hans"] {
            assert!(!is_rtl(ltr), "{ltr} should be LTR");
        }
    }

    #[gpui::test]
    fn locale_state_global_updates_reactively(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert_eq!(current_locale(cx), "en");
            assert_eq!(t("Main language", cx), "Main language");
            assert_eq!(set_locale("ko-KR", cx), "ko");
            assert_eq!(current_locale(cx), "ko");
            assert_eq!(t("Main language", cx), "기본 언어");
            assert_eq!(tf("Invite {slot}", &[("slot", "1")], cx), "초대권 1");
            assert_eq!(set_locale("en", cx), "en");
            assert_eq!(t("Main language", cx), "Main language");
        });
    }

    #[test]
    fn overlay_translates_camera_backgrounds_and_settings_strings_across_all_overlay_locales() {
        const OVERLAY_LOCALES: &[&str] = &[
            "ko", "ja", "es", "fr", "de", "zh", "pt", "it", "ru", "ar", "nl", "pl", "tr", "vi",
            "sv", "uk", "id", "th", "hi",
        ];
        const CAMERA_BACKGROUNDS: &[&str] =
            &["Background", "None", "Blur", "Studio", "Dusk", "Daylight"];
        const PAGES_STRINGS: &[&str] = &[
            "Languages",
            "Select sound",
            "5 sec",
            "10 sec",
            "15 sec",
            "30 sec",
            "1 min",
            "2 min",
            "Dictation shortcut unavailable",
            "Keyboard cancel shortcut is not assigned by your desktop. Use the Cancel button to cancel dictation.",
            "Quit",
        ];

        for &locale in OVERLAY_LOCALES {
            for &msgid in CAMERA_BACKGROUNDS.iter().chain(PAGES_STRINGS.iter()) {
                let resolved = t_resolved_for(locale, msgid);
                assert_eq!(
                    resolved.locale, locale,
                    "overlay locale {locale} did not resolve {msgid:?}"
                );
                assert!(
                    !resolved.text.is_empty(),
                    "overlay locale {locale} had empty translation for {msgid:?}"
                );
            }
        }
    }
}
