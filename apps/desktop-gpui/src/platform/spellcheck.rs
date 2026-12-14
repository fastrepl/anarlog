//! Native spellchecking across macOS (`NSSpellChecker`), Windows (`ISpellCheckerFactory` COM),
//! and Linux (`libenchant-2` loaded dynamically via `libloading`).

use std::{
    collections::HashSet,
    ops::Range,
    sync::{Arc, OnceLock, RwLock},
};

use unicode_segmentation::UnicodeSegmentation;

/// A misspelled word inside checked text, represented by its UTF-8 byte range.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Misspelling {
    pub range: Range<usize>,
}

/// Platform-backed spellchecker interface.
pub trait SpellChecker: Send + Sync {
    /// Returns UTF-8 byte ranges of misspelled words in `text`.
    fn check(&self, text: &str) -> Vec<Misspelling>;
    /// Returns candidate replacement spellings for `word`.
    fn suggestions(&self, word: &str) -> Vec<String>;
    /// Ignores `word` for the remainder of the session.
    fn ignore(&self, word: &str);
    /// Adds `word` to the user's persistent personal dictionary.
    fn learn(&self, word: &str);
    /// Returns true when the backend is a no-op stub (headless/test/unavailable dictionary).
    fn is_noop(&self) -> bool {
        false
    }
}

/// Returns the process-wide native spellchecker (or a no-op fallback in test/headless mode
/// or when no OS dictionary backend is available).
pub fn shared() -> Arc<dyn SpellChecker> {
    if cfg!(test) || super::os::headless() {
        return Arc::new(NoopSpellChecker);
    }
    static CHECKER: OnceLock<Arc<dyn SpellChecker>> = OnceLock::new();
    CHECKER
        .get_or_init(|| Arc::new(SessionSpellChecker::new(platform_backend())))
        .clone()
}

/// Wraps a backend with an immediate in-memory ignored/learned word set so ignoring or
/// learning a word takes effect instantaneously across all platforms.
pub struct SessionSpellChecker {
    inner: Arc<dyn SpellChecker>,
    ignored: RwLock<HashSet<String>>,
}

impl SessionSpellChecker {
    pub fn new(inner: Arc<dyn SpellChecker>) -> Self {
        Self {
            inner,
            ignored: RwLock::new(HashSet::new()),
        }
    }

    fn is_ignored(&self, word: &str) -> bool {
        self.ignored
            .read()
            .map(|set| set.contains(word))
            .unwrap_or(false)
    }
}

impl SpellChecker for SessionSpellChecker {
    fn check(&self, text: &str) -> Vec<Misspelling> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let skipped = skipped_spans(text);
        self.inner
            .check(text)
            .into_iter()
            .filter(|m| {
                if m.range.start >= m.range.end || m.range.end > text.len() {
                    return false;
                }
                if !text.is_char_boundary(m.range.start) || !text.is_char_boundary(m.range.end) {
                    return false;
                }
                if skipped
                    .iter()
                    .any(|span| m.range.start < span.end && m.range.end > span.start)
                {
                    return false;
                }
                let word = &text[m.range.clone()];
                should_check_word(word) && !self.is_ignored(word)
            })
            .collect()
    }

    fn suggestions(&self, word: &str) -> Vec<String> {
        if word.trim().is_empty() {
            return Vec::new();
        }
        self.inner.suggestions(word)
    }

    fn ignore(&self, word: &str) {
        let word = word.trim();
        if word.is_empty() {
            return;
        }
        if let Ok(mut set) = self.ignored.write() {
            set.insert(word.to_owned());
        }
        self.inner.ignore(word);
    }

    fn learn(&self, word: &str) {
        let word = word.trim();
        if word.is_empty() {
            return;
        }
        if let Ok(mut set) = self.ignored.write() {
            set.insert(word.to_owned());
        }
        self.inner.learn(word);
    }

    fn is_noop(&self) -> bool {
        self.inner.is_noop()
    }
}

struct NoopSpellChecker;

impl SpellChecker for NoopSpellChecker {
    fn check(&self, _: &str) -> Vec<Misspelling> {
        Vec::new()
    }

    fn suggestions(&self, _: &str) -> Vec<String> {
        Vec::new()
    }

    fn ignore(&self, _: &str) {}

    fn learn(&self, _: &str) {}

    fn is_noop(&self) -> bool {
        true
    }
}

/// Returns byte ranges of candidate words to spellcheck, excluding URLs, email addresses,
/// numbers/alphanumeric codes, single-character tokens, and short ALL-CAPS acronyms.
pub fn tokenize_words(text: &str) -> Vec<Range<usize>> {
    let skipped = skipped_spans(text);
    text.unicode_word_indices()
        .filter_map(|(start, word)| {
            let range = start..start + word.len();
            if skipped
                .iter()
                .any(|span| range.start < span.end && range.end > span.start)
            {
                return None;
            }
            should_check_word(word).then_some(range)
        })
        .collect()
}

fn should_check_word(word: &str) -> bool {
    let mut chars = 0usize;
    let mut has_alpha = false;
    let mut all_upper = true;
    for ch in word.chars() {
        if ch.is_numeric() {
            return false;
        }
        if ch.is_alphabetic() {
            has_alpha = true;
            if !ch.is_uppercase() {
                all_upper = false;
            }
        }
        chars += 1;
    }
    if chars < 2 || !has_alpha {
        return false;
    }
    if all_upper && chars <= 6 {
        return false;
    }
    true
}

/// Byte ranges of URLs and email addresses that spellchecking should skip.
fn skipped_spans(text: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for part in text.split_inclusive(char::is_whitespace) {
        let token = part.trim_end_matches(char::is_whitespace);
        let token_len = token.len();
        if token_len > 0 {
            let trimmed_start = token.len()
                - token
                    .trim_start_matches(['(', '[', '{', '<', '"', '\''])
                    .len();
            let trimmed = &token[trimmed_start..];
            let trimmed = trimmed.trim_end_matches([')', ']', '}', '>', '"', '\'', '.', ',', ';']);
            let lower = trimmed.to_ascii_lowercase();
            let is_url = lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("www.")
                || lower.starts_with("mailto:");
            if is_url {
                let span_start = start + trimmed_start;
                spans.push(span_start..span_start + trimmed.len());
            } else {
                let bytes = token.as_bytes();
                for (at, &byte) in bytes.iter().enumerate() {
                    if byte != b'@' {
                        continue;
                    }
                    let mut local_start = at;
                    while local_start > 0 {
                        let b = bytes[local_start - 1];
                        if b.is_ascii_alphanumeric()
                            || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
                        {
                            local_start -= 1;
                        } else {
                            break;
                        }
                    }
                    while local_start < at && bytes[local_start] == b'.' {
                        local_start += 1;
                    }
                    let mut domain_end = at + 1;
                    while domain_end < bytes.len() {
                        let b = bytes[domain_end];
                        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.') {
                            domain_end += 1;
                        } else {
                            break;
                        }
                    }
                    while domain_end > at + 1 && bytes[domain_end - 1] == b'.' {
                        domain_end -= 1;
                    }
                    let local = &token[local_start..at];
                    let domain = &token[at + 1..domain_end];
                    if !local.is_empty()
                        && domain.contains('.')
                        && !domain.starts_with('.')
                        && !domain.contains("..")
                    {
                        spans.push(start + local_start..start + domain_end);
                    }
                }
            }
        }
        start += part.len();
    }
    spans
}

/// Converts a UTF-16 code-unit `(start, len)` span into a UTF-8 byte range in `text`.
/// Returns `None` if empty, out of bounds, or splitting a UTF-16 surrogate pair.
pub fn utf16_range_to_utf8(
    text: &str,
    start_utf16: usize,
    len_utf16: usize,
) -> Option<Range<usize>> {
    if len_utf16 == 0 {
        return None;
    }
    let end_utf16 = start_utf16.checked_add(len_utf16)?;
    let mut units = 0usize;
    let mut start_byte = None;
    let mut end_byte = None;
    for (byte, ch) in text.char_indices() {
        if units == start_utf16 {
            start_byte = Some(byte);
        }
        if units == end_utf16 {
            end_byte = Some(byte);
            break;
        }
        units += ch.len_utf16();
        if start_byte.is_none() && units > start_utf16 {
            return None;
        }
        if start_byte.is_some() && units > end_utf16 {
            return None;
        }
    }
    if end_byte.is_none() && units == end_utf16 {
        end_byte = Some(text.len());
    }
    let start_byte = start_byte?;
    let end_byte = end_byte?;
    (start_byte < end_byte).then_some(start_byte..end_byte)
}

fn platform_backend() -> Arc<dyn SpellChecker> {
    #[cfg(target_os = "macos")]
    {
        macos::MacSpellChecker::new()
            .map(|checker| Arc::new(checker) as Arc<dyn SpellChecker>)
            .unwrap_or_else(|| Arc::new(NoopSpellChecker))
    }
    #[cfg(target_os = "windows")]
    {
        windows_backend::WindowsSpellChecker::new()
            .map(|checker| Arc::new(checker) as Arc<dyn SpellChecker>)
            .unwrap_or_else(|| Arc::new(NoopSpellChecker))
    }
    #[cfg(target_os = "linux")]
    {
        linux::LinuxSpellChecker::new()
            .map(|checker| Arc::new(checker) as Arc<dyn SpellChecker>)
            .unwrap_or_else(|| Arc::new(NoopSpellChecker))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Arc::new(NoopSpellChecker)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        ffi::{CStr, c_char, c_void},
        ptr,
        sync::Mutex,
    };

    use objc2::{
        Encode, Encoding, RefEncode, class, msg_send,
        rc::autoreleasepool,
        runtime::{AnyObject, Bool},
    };

    use super::{Misspelling, SpellChecker, utf16_range_to_utf8};

    // Foundation's `NSNotFound` is `NSIntegerMax` on 64-bit macOS.
    const NS_NOT_FOUND: usize = isize::MAX as usize;
    const NS_UTF8_STRING_ENCODING: usize = 4;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct NSRange {
        location: usize,
        length: usize,
    }

    unsafe impl Encode for NSRange {
        const ENCODING: Encoding =
            Encoding::Struct("_NSRange", &[usize::ENCODING, usize::ENCODING]);
    }

    unsafe impl RefEncode for NSRange {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
    }

    struct Inner {
        tag: isize,
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if !checker.is_null() {
                    let _: () = msg_send![checker, closeSpellDocumentWithTag: self.tag];
                }
            });
        }
    }

    pub struct MacSpellChecker {
        inner: Mutex<Inner>,
    }

    impl MacSpellChecker {
        pub fn new() -> Option<Self> {
            let tag = autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if checker.is_null() {
                    return None;
                }
                let tag: isize = msg_send![class!(NSSpellChecker), uniqueSpellDocumentTag];
                Some(tag)
            })?;
            Some(Self {
                inner: Mutex::new(Inner { tag }),
            })
        }

        /// Creates an autoreleased `NSString` from a UTF-8 Rust slice.
        /// Caller must be inside an `autoreleasepool`.
        unsafe fn ns_string(text: &str) -> *mut AnyObject {
            unsafe {
                let alloc: *mut AnyObject = msg_send![class!(NSString), alloc];
                let ns: *mut AnyObject = msg_send![
                    alloc,
                    initWithBytes: text.as_ptr().cast::<c_void>(),
                    length: text.len(),
                    encoding: NS_UTF8_STRING_ENCODING
                ];
                let _: *mut AnyObject = msg_send![ns, autorelease];
                ns
            }
        }
        /// Returns the active `NSSpellChecker` language (`NSString*`). Passing `nil` when
        /// `automaticallyIdentifiesLanguages` is enabled makes `checkSpellingOfString:` return
        /// `NSNotFound` on short phrases without an orthography pass; passing the checker's
        /// configured language ensures reliable detection.
        unsafe fn active_language(checker: *mut AnyObject) -> *mut AnyObject {
            unsafe {
                let lang: *mut AnyObject = msg_send![checker, language];
                if !lang.is_null() {
                    let len: usize = msg_send![lang, length];
                    if len > 0 {
                        return lang;
                    }
                }
                Self::ns_string("en")
            }
        }
    }

    impl SpellChecker for MacSpellChecker {
        fn check(&self, text: &str) -> Vec<Misspelling> {
            let Ok(inner) = self.inner.lock() else {
                return Vec::new();
            };
            let utf16_len = text.encode_utf16().count();
            if utf16_len == 0 {
                return Vec::new();
            }
            autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if checker.is_null() {
                    return Vec::new();
                }
                let ns_text = Self::ns_string(text);
                if ns_text.is_null() {
                    return Vec::new();
                }
                let language = Self::active_language(checker);
                let mut results = Vec::new();
                let mut offset = 0usize;
                while offset < utf16_len {
                    let range: NSRange = msg_send![
                        checker,
                        checkSpellingOfString: ns_text,
                        startingAt: offset as isize,
                        language: language,
                        wrap: Bool::NO,
                        inSpellDocumentWithTag: inner.tag,
                        wordCount: ptr::null_mut::<isize>()
                    ];
                    if range.location == NS_NOT_FOUND
                        || range.length == 0
                        || range.location >= utf16_len
                    {
                        break;
                    }
                    if let Some(bytes) = utf16_range_to_utf8(text, range.location, range.length) {
                        results.push(Misspelling { range: bytes });
                    }
                    let next = range.location.saturating_add(range.length);
                    if next <= offset {
                        break;
                    }
                    offset = next;
                }
                results
            })
        }

        fn suggestions(&self, word: &str) -> Vec<String> {
            let Ok(inner) = self.inner.lock() else {
                return Vec::new();
            };
            let utf16_len = word.encode_utf16().count();
            if utf16_len == 0 {
                return Vec::new();
            }
            autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if checker.is_null() {
                    return Vec::new();
                }
                let ns_word = Self::ns_string(word);
                if ns_word.is_null() {
                    return Vec::new();
                }
                let language = Self::active_language(checker);
                let range = NSRange {
                    location: 0,
                    length: utf16_len,
                };
                let guesses: *mut AnyObject = msg_send![
                    checker,
                    guessesForWordRange: range,
                    inString: ns_word,
                    language: language,
                    inSpellDocumentWithTag: inner.tag
                ];
                if guesses.is_null() {
                    return Vec::new();
                }
                let count: usize = msg_send![guesses, count];
                let mut results = Vec::with_capacity(count.min(8));
                for index in 0..count.min(8) {
                    let item: *mut AnyObject = msg_send![guesses, objectAtIndex: index];
                    if item.is_null() {
                        continue;
                    }
                    let utf8: *const c_char = msg_send![item, UTF8String];
                    if !utf8.is_null()
                        && let Ok(suggestion) = CStr::from_ptr(utf8).to_str()
                    {
                        results.push(suggestion.to_owned());
                    }
                }
                results
            })
        }

        fn ignore(&self, word: &str) {
            let Ok(inner) = self.inner.lock() else {
                return;
            };
            autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if checker.is_null() {
                    return;
                }
                let ns_word = Self::ns_string(word);
                if !ns_word.is_null() {
                    let _: () =
                        msg_send![checker, ignoreWord: ns_word, inSpellDocumentWithTag: inner.tag];
                }
            });
        }

        fn learn(&self, word: &str) {
            let Ok(_inner) = self.inner.lock() else {
                return;
            };
            autoreleasepool(|_| unsafe {
                let checker: *mut AnyObject = msg_send![class!(NSSpellChecker), sharedSpellChecker];
                if checker.is_null() {
                    return;
                }
                let ns_word = Self::ns_string(word);
                if !ns_word.is_null() {
                    let _: () = msg_send![checker, learnWord: ns_word];
                }
            });
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_backend {
    use std::{
        ffi::c_void,
        ptr,
        sync::{Mutex, mpsc},
        thread,
    };

    use windows::{
        Win32::{
            Foundation::S_OK,
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IEnumString,
            },
        },
        core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR},
    };

    use super::{Misspelling, SpellChecker, utf16_range_to_utf8};

    const CLSID_SPELL_CHECKER_FACTORY: GUID =
        GUID::from_u128(0x7ab36653_1796_484b_bdfa_e74f1db7c1dc);
    const IID_ISPELL_CHECKER_FACTORY: GUID =
        GUID::from_u128(0x8e018a9d_2415_4677_bf08_794ea61f94bb);

    #[allow(dead_code)]
    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct ISpellCheckerFactoryVtbl {
        base: IUnknownVtbl,
        supported_languages: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        is_supported: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut BOOL) -> HRESULT,
        create_spell_checker:
            unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut c_void) -> HRESULT,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct ISpellCheckerVtbl {
        base: IUnknownVtbl,
        language_tag: unsafe extern "system" fn(*mut c_void, *mut PWSTR) -> HRESULT,
        check: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut c_void) -> HRESULT,
        suggest: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut c_void) -> HRESULT,
        add: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        ignore: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct IEnumSpellingErrorVtbl {
        base: IUnknownVtbl,
        next: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct ISpellingErrorVtbl {
        base: IUnknownVtbl,
        start_index: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        length: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        corrective_action: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
        replacement: unsafe extern "system" fn(*mut c_void, *mut PWSTR) -> HRESULT,
    }

    struct ComPtr<V> {
        raw: *mut c_void,
        _vtbl: std::marker::PhantomData<V>,
    }

    impl<V> ComPtr<V> {
        unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
            (!raw.is_null()).then_some(Self {
                raw,
                _vtbl: std::marker::PhantomData,
            })
        }

        unsafe fn vtbl(&self) -> &V {
            unsafe { &**self.raw.cast::<*const V>() }
        }
    }

    impl<V> Drop for ComPtr<V> {
        fn drop(&mut self) {
            unsafe {
                let vtbl = &**self.raw.cast::<*const IUnknownVtbl>();
                (vtbl.release)(self.raw);
            }
        }
    }

    struct ComGuard;

    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    enum Command {
        Check(String, mpsc::Sender<Vec<Misspelling>>),
        Suggest(String, mpsc::Sender<Vec<String>>),
        Ignore(String),
        Learn(String),
    }

    pub struct WindowsSpellChecker {
        sender: Mutex<mpsc::Sender<Command>>,
    }

    impl WindowsSpellChecker {
        pub fn new() -> Option<Self> {
            let (tx, rx) = mpsc::channel::<Command>();
            let (ready_tx, ready_rx) = mpsc::channel::<bool>();
            thread::Builder::new()
                .name("anarlog-spellcheck".into())
                .spawn(move || run_worker(rx, ready_tx))
                .ok()?;
            if ready_rx.recv().ok() != Some(true) {
                return None;
            }
            Some(Self {
                sender: Mutex::new(tx),
            })
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn drain_enum_string(raw: *mut c_void, limit: usize) -> Vec<String> {
        if raw.is_null() {
            return Vec::new();
        }
        let enumerator = unsafe { IEnumString::from_raw(raw) };
        let mut results = Vec::new();
        while results.len() < limit {
            let mut slot = [PWSTR::null()];
            let mut fetched = 0u32;
            let hr = unsafe { enumerator.Next(&mut slot, Some(ptr::from_mut(&mut fetched))) };
            if hr != S_OK || fetched == 0 {
                break;
            }
            let item = slot[0];
            if !item.is_null() {
                if let Ok(value) = unsafe { item.to_string() } {
                    results.push(value);
                }
                unsafe { CoTaskMemFree(Some(item.0.cast::<c_void>().cast_const())) };
            }
        }
        results
    }

    fn create_checker() -> Option<ComPtr<ISpellCheckerVtbl>> {
        unsafe {
            let unknown: IUnknown =
                CoCreateInstance(&CLSID_SPELL_CHECKER_FACTORY, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut factory_raw = ptr::null_mut();
            let unk_raw = unknown.as_raw();
            let unk_vtbl = &**unk_raw.cast::<*const IUnknownVtbl>();
            (unk_vtbl.query_interface)(unk_raw, &IID_ISPELL_CHECKER_FACTORY, &mut factory_raw)
                .ok()
                .ok()?;
            let factory = ComPtr::<ISpellCheckerFactoryVtbl>::from_raw(factory_raw)?;

            let mut candidates = Vec::new();
            if let Some(locale) = sys_locale::get_locale() {
                candidates.push(locale.replace('_', "-"));
            }
            candidates.push("en-US".to_owned());
            let mut langs_raw = ptr::null_mut();
            if (factory.vtbl().supported_languages)(factory.raw, &mut langs_raw).is_ok() {
                candidates.extend(drain_enum_string(langs_raw, 8));
            }

            for tag in candidates {
                let tag_w = wide(&tag);
                let mut supported = BOOL(0);
                if (factory.vtbl().is_supported)(
                    factory.raw,
                    PCWSTR(tag_w.as_ptr()),
                    &mut supported,
                )
                .is_ok()
                    && supported.as_bool()
                {
                    let mut checker_raw = ptr::null_mut();
                    if (factory.vtbl().create_spell_checker)(
                        factory.raw,
                        PCWSTR(tag_w.as_ptr()),
                        &mut checker_raw,
                    )
                    .is_ok()
                        && let Some(checker) = ComPtr::<ISpellCheckerVtbl>::from_raw(checker_raw)
                    {
                        return Some(checker);
                    }
                }
            }
            None
        }
    }

    fn run_worker(rx: mpsc::Receiver<Command>, ready: mpsc::Sender<bool>) {
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.is_err() {
            let _ = ready.send(false);
            return;
        }
        let _com = ComGuard;
        let Some(checker) = create_checker() else {
            let _ = ready.send(false);
            return;
        };
        let _ = ready.send(true);

        while let Ok(command) = rx.recv() {
            match command {
                Command::Check(text, reply) => {
                    let mut misspellings = Vec::new();
                    let text_w = wide(&text);
                    unsafe {
                        let mut enum_raw = ptr::null_mut();
                        if (checker.vtbl().check)(
                            checker.raw,
                            PCWSTR(text_w.as_ptr()),
                            &mut enum_raw,
                        )
                        .is_ok()
                            && let Some(errors) =
                                ComPtr::<IEnumSpellingErrorVtbl>::from_raw(enum_raw)
                        {
                            loop {
                                let mut err_raw = ptr::null_mut();
                                let hr = (errors.vtbl().next)(errors.raw, &mut err_raw);
                                if hr != S_OK {
                                    break;
                                }
                                let Some(error) = ComPtr::<ISpellingErrorVtbl>::from_raw(err_raw)
                                else {
                                    break;
                                };
                                let mut action = 0i32;
                                let _ = (error.vtbl().corrective_action)(error.raw, &mut action);
                                // CORRECTIVE_ACTION_NONE = 0
                                if action == 0 {
                                    continue;
                                }
                                let mut start = 0u32;
                                let mut length = 0u32;
                                if (error.vtbl().start_index)(error.raw, &mut start).is_ok()
                                    && (error.vtbl().length)(error.raw, &mut length).is_ok()
                                    && let Some(range) =
                                        utf16_range_to_utf8(&text, start as usize, length as usize)
                                {
                                    misspellings.push(Misspelling { range });
                                }
                            }
                        }
                    }
                    let _ = reply.send(misspellings);
                }
                Command::Suggest(word, reply) => {
                    let word_w = wide(&word);
                    let suggestions = unsafe {
                        let mut enum_raw = ptr::null_mut();
                        if (checker.vtbl().suggest)(
                            checker.raw,
                            PCWSTR(word_w.as_ptr()),
                            &mut enum_raw,
                        )
                        .is_ok()
                        {
                            drain_enum_string(enum_raw, 8)
                        } else {
                            Vec::new()
                        }
                    };
                    let _ = reply.send(suggestions);
                }
                Command::Ignore(word) => {
                    let word_w = wide(&word);
                    unsafe {
                        let _ = (checker.vtbl().ignore)(checker.raw, PCWSTR(word_w.as_ptr()));
                    }
                }
                Command::Learn(word) => {
                    let word_w = wide(&word);
                    unsafe {
                        let _ = (checker.vtbl().add)(checker.raw, PCWSTR(word_w.as_ptr()));
                    }
                }
            }
        }
    }

    impl SpellChecker for WindowsSpellChecker {
        fn check(&self, text: &str) -> Vec<Misspelling> {
            let Ok(sender) = self.sender.lock() else {
                return Vec::new();
            };
            let (tx, rx) = mpsc::channel();
            if sender.send(Command::Check(text.to_owned(), tx)).is_err() {
                return Vec::new();
            }
            rx.recv().unwrap_or_default()
        }

        fn suggestions(&self, word: &str) -> Vec<String> {
            let Ok(sender) = self.sender.lock() else {
                return Vec::new();
            };
            let (tx, rx) = mpsc::channel();
            if sender.send(Command::Suggest(word.to_owned(), tx)).is_err() {
                return Vec::new();
            }
            rx.recv().unwrap_or_default()
        }

        fn ignore(&self, word: &str) {
            if let Ok(sender) = self.sender.lock() {
                let _ = sender.send(Command::Ignore(word.to_owned()));
            }
        }

        fn learn(&self, word: &str) {
            if let Ok(sender) = self.sender.lock() {
                let _ = sender.send(Command::Learn(word.to_owned()));
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::{CStr, CString, c_char, c_int, c_void},
        sync::Mutex,
    };

    use libloading::Library;

    use super::{Misspelling, SpellChecker, tokenize_words};

    type BrokerInit = unsafe extern "C" fn() -> *mut c_void;
    type BrokerFree = unsafe extern "C" fn(*mut c_void);
    type BrokerRequestDict = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    type BrokerFreeDict = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type DictCheck = unsafe extern "C" fn(*mut c_void, *const c_char, isize) -> c_int;
    type DictSuggest =
        unsafe extern "C" fn(*mut c_void, *const c_char, isize, *mut usize) -> *mut *mut c_char;
    type DictFreeStringList = unsafe extern "C" fn(*mut c_void, *mut *mut c_char);
    type DictAddWord = unsafe extern "C" fn(*mut c_void, *const c_char, isize);

    struct EnchantApi {
        broker_free: BrokerFree,
        broker_free_dict: BrokerFreeDict,
        dict_check: DictCheck,
        dict_suggest: DictSuggest,
        dict_free_string_list: DictFreeStringList,
        dict_add_to_session: DictAddWord,
        dict_add: DictAddWord,
    }

    struct Inner {
        broker: *mut c_void,
        dict: *mut c_void,
        api: EnchantApi,
        // Keep the loaded library alive until after broker/dict are freed in `Drop`.
        _library: Library,
    }

    // SAFETY: Enchant broker/dict handles are exclusively accessed under `Mutex<Inner>`.
    unsafe impl Send for Inner {}

    impl Drop for Inner {
        fn drop(&mut self) {
            unsafe {
                if !self.dict.is_null() && !self.broker.is_null() {
                    (self.api.broker_free_dict)(self.broker, self.dict);
                }
                if !self.broker.is_null() {
                    (self.api.broker_free)(self.broker);
                }
            }
        }
    }

    pub struct LinuxSpellChecker {
        inner: Mutex<Inner>,
    }

    impl LinuxSpellChecker {
        pub fn new() -> Option<Self> {
            unsafe {
                let library = Library::new("libenchant-2.so.2")
                    .or_else(|_| Library::new("libenchant-2.so"))
                    .ok()?;
                let broker_init: BrokerInit =
                    *library.get::<BrokerInit>(b"enchant_broker_init\0").ok()?;
                let broker_free: BrokerFree =
                    *library.get::<BrokerFree>(b"enchant_broker_free\0").ok()?;
                let broker_request_dict: BrokerRequestDict = *library
                    .get::<BrokerRequestDict>(b"enchant_broker_request_dict\0")
                    .ok()?;
                let broker_free_dict: BrokerFreeDict = *library
                    .get::<BrokerFreeDict>(b"enchant_broker_free_dict\0")
                    .ok()?;
                let dict_check: DictCheck =
                    *library.get::<DictCheck>(b"enchant_dict_check\0").ok()?;
                let dict_suggest: DictSuggest =
                    *library.get::<DictSuggest>(b"enchant_dict_suggest\0").ok()?;
                let dict_free_string_list: DictFreeStringList = *library
                    .get::<DictFreeStringList>(b"enchant_dict_free_string_list\0")
                    .ok()?;
                let dict_add_to_session: DictAddWord = *library
                    .get::<DictAddWord>(b"enchant_dict_add_to_session\0")
                    .ok()?;
                let dict_add: DictAddWord =
                    *library.get::<DictAddWord>(b"enchant_dict_add\0").ok()?;

                let broker = broker_init();
                if broker.is_null() {
                    return None;
                }
                let mut candidates = Vec::new();
                if let Some(locale) = sys_locale::get_locale() {
                    candidates.push(locale.replace('-', "_"));
                    if let Some((lang, _)) = locale.split_once(['-', '_']) {
                        candidates.push(lang.to_owned());
                    }
                }
                for fallback in ["en_US", "en_GB", "en"] {
                    candidates.push(fallback.to_owned());
                }
                let mut dict = std::ptr::null_mut();
                for tag in candidates {
                    let Ok(tag) = CString::new(tag) else {
                        continue;
                    };
                    let handle = broker_request_dict(broker, tag.as_ptr());
                    if !handle.is_null() {
                        dict = handle;
                        break;
                    }
                }
                if dict.is_null() {
                    broker_free(broker);
                    return None;
                }
                Some(Self {
                    inner: Mutex::new(Inner {
                        broker,
                        dict,
                        api: EnchantApi {
                            broker_free,
                            broker_free_dict,
                            dict_check,
                            dict_suggest,
                            dict_free_string_list,
                            dict_add_to_session,
                            dict_add,
                        },
                        _library: library,
                    }),
                })
            }
        }
    }

    impl SpellChecker for LinuxSpellChecker {
        fn check(&self, text: &str) -> Vec<Misspelling> {
            let Ok(inner) = self.inner.lock() else {
                return Vec::new();
            };
            let mut results = Vec::new();
            for range in tokenize_words(text) {
                let word = &text[range.clone()];
                let rc = unsafe {
                    (inner.api.dict_check)(
                        inner.dict,
                        word.as_ptr().cast::<c_char>(),
                        word.len() as isize,
                    )
                };
                if rc > 0 {
                    results.push(Misspelling { range });
                }
            }
            results
        }

        fn suggestions(&self, word: &str) -> Vec<String> {
            let Ok(inner) = self.inner.lock() else {
                return Vec::new();
            };
            if word.is_empty() {
                return Vec::new();
            }
            unsafe {
                let mut count = 0usize;
                let list = (inner.api.dict_suggest)(
                    inner.dict,
                    word.as_ptr().cast::<c_char>(),
                    word.len() as isize,
                    &mut count,
                );
                if list.is_null() {
                    return Vec::new();
                }
                let mut results = Vec::with_capacity(count.min(8));
                for index in 0..count.min(8) {
                    let entry = *list.add(index);
                    if !entry.is_null()
                        && let Ok(text) = CStr::from_ptr(entry).to_str()
                    {
                        results.push(text.to_owned());
                    }
                }
                (inner.api.dict_free_string_list)(inner.dict, list);
                results
            }
        }

        fn ignore(&self, word: &str) {
            let Ok(inner) = self.inner.lock() else {
                return;
            };
            if !word.is_empty() {
                unsafe {
                    (inner.api.dict_add_to_session)(
                        inner.dict,
                        word.as_ptr().cast::<c_char>(),
                        word.len() as isize,
                    );
                }
            }
        }

        fn learn(&self, word: &str) {
            let Ok(inner) = self.inner.lock() else {
                return;
            };
            if !word.is_empty() {
                unsafe {
                    (inner.api.dict_add)(
                        inner.dict,
                        word.as_ptr().cast::<c_char>(),
                        word.len() as isize,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubChecker {
        flagged: HashSet<String>,
        ignored: RwLock<Vec<String>>,
        learned: RwLock<Vec<String>>,
    }

    impl StubChecker {
        fn new(words: &[&str]) -> Self {
            Self {
                flagged: words.iter().map(|word| (*word).to_owned()).collect(),
                ignored: RwLock::new(Vec::new()),
                learned: RwLock::new(Vec::new()),
            }
        }
    }

    impl SpellChecker for StubChecker {
        fn check(&self, text: &str) -> Vec<Misspelling> {
            tokenize_words(text)
                .into_iter()
                .filter(|range| self.flagged.contains(&text[range.clone()]))
                .map(|range| Misspelling { range })
                .collect()
        }

        fn suggestions(&self, word: &str) -> Vec<String> {
            if word == "teh" {
                vec!["the".into(), "tea".into()]
            } else {
                Vec::new()
            }
        }

        fn ignore(&self, word: &str) {
            self.ignored.write().unwrap().push(word.to_owned());
        }

        fn learn(&self, word: &str) {
            self.learned.write().unwrap().push(word.to_owned());
        }
    }

    #[test]
    fn tokenize_words_skips_urls_emails_numbers_and_short_acronyms() {
        let text = "Check https://example.com/wrng and team@anarlog.so for v2 GPUI wrng don't";
        let words: Vec<&str> = tokenize_words(text)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(words, ["Check", "and", "for", "wrng", "don't"]);

        // Email skip-span ends at the address boundary so adjacent prose is still spellchecked.
        let adjacent = "team@example.com,wrng,";
        let adjacent_words: Vec<&str> = tokenize_words(adjacent)
            .into_iter()
            .map(|range| &adjacent[range])
            .collect();
        assert_eq!(adjacent_words, ["wrng"]);
    }

    #[test]
    fn utf16_range_conversion_handles_surrogate_pairs_and_rejects_splits() {
        let text = "a😀teh漢";
        // 'a' (1), '😀' (2 UTF-16 units, 4 UTF-8 bytes), "teh" (3), '漢' (1)
        assert_eq!(utf16_range_to_utf8(text, 3, 3), Some(5..8));
        assert_eq!(&text[5..8], "teh");
        assert_eq!(utf16_range_to_utf8(text, 2, 1), None);
        assert_eq!(utf16_range_to_utf8(text, 6, 5), None);
    }

    #[test]
    fn session_spellchecker_filters_ignored_and_learned_words_immediately() {
        let stub = Arc::new(StubChecker::new(&["teh", "wrogn"]));
        let session = SessionSpellChecker::new(stub.clone());
        let text = "Fix teh wrogn URL https://teh.example/wrogn";
        let initial: Vec<&str> = session
            .check(text)
            .into_iter()
            .map(|m| &text[m.range])
            .collect();
        assert_eq!(initial, ["teh", "wrogn"]);
        assert_eq!(session.suggestions("teh"), ["the", "tea"]);

        session.ignore("teh");
        let after_ignore: Vec<&str> = session
            .check(text)
            .into_iter()
            .map(|m| &text[m.range])
            .collect();
        assert_eq!(after_ignore, ["wrogn"]);
        assert_eq!(*stub.ignored.read().unwrap(), ["teh"]);

        session.learn("wrogn");
        assert!(session.check(text).is_empty());
        assert_eq!(*stub.learned.read().unwrap(), ["wrogn"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_spellchecker_flags_obvious_misspelling_and_returns_suggestions() {
        let Some(checker) = macos::MacSpellChecker::new() else {
            return;
        };
        let session = SessionSpellChecker::new(Arc::new(checker));
        // On a busy runner the spell service can time out while it starts ("NSSpellServer
        // findMisspelledWordInString timed out") and answer nothing, so ask until it answers.
        fn answered<T>(ask: impl Fn() -> T, done: impl Fn(&T) -> bool) -> T {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let answer = ask();
                if done(&answer) || std::time::Instant::now() >= deadline {
                    return answer;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }

        let text = "This has a speling mistake";
        let flags_speling = |misspellings: &Vec<Misspelling>| {
            misspellings
                .iter()
                .any(|m| &text[m.range.clone()] == "speling")
        };
        let misspellings = answered(|| session.check(text), flags_speling);
        assert!(
            flags_speling(&misspellings),
            "expected NSSpellChecker to flag 'speling', got {misspellings:?}"
        );
        let suggestions = answered(
            || session.suggestions("speling"),
            |suggestions| suggestions.iter().any(|s| s == "spelling"),
        );
        assert!(
            suggestions.iter().any(|s| s == "spelling"),
            "expected 'spelling' in suggestions: {suggestions:?}"
        );
    }
}
