use std::sync::OnceLock;

use chrono::{Datelike, Timelike};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::syntax::{FileId, Source};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_kit::fonts::{FontSearcher, FontSlot};

static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
static FONTS: OnceLock<Fonts> = OnceLock::new();

static WORDMARK: &[u8] = include_bytes!("../../assets/anarlog-logo.svg");

struct Fonts {
    bundled: Vec<Font>,
    installed: Vec<FontSlot>,
    book: LazyHash<FontBook>,
}

fn library() -> &'static LazyHash<Library> {
    LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

fn fonts() -> &'static Fonts {
    FONTS.get_or_init(|| {
        let mut bundled: Vec<Font> = typst_assets::fonts()
            .flat_map(|data| Font::iter(Bytes::new(data)))
            .collect();

        const PRETENDARD_REGULAR: &[u8] = include_bytes!("../../fonts/Pretendard-Regular.otf");
        const PRETENDARD_MEDIUM: &[u8] = include_bytes!("../../fonts/Pretendard-Medium.otf");
        const PRETENDARD_SEMIBOLD: &[u8] = include_bytes!("../../fonts/Pretendard-SemiBold.otf");
        const PRETENDARD_BOLD: &[u8] = include_bytes!("../../fonts/Pretendard-Bold.otf");

        bundled.extend(Font::iter(Bytes::new(PRETENDARD_REGULAR)));
        bundled.extend(Font::iter(Bytes::new(PRETENDARD_MEDIUM)));
        bundled.extend(Font::iter(Bytes::new(PRETENDARD_SEMIBOLD)));
        bundled.extend(Font::iter(Bytes::new(PRETENDARD_BOLD)));

        let mut book = FontBook::from_fonts(bundled.iter());
        let installed = FontSearcher::new().search();
        for index in 0..installed.fonts.len() {
            if let Some(info) = installed.book.info(index) {
                book.push(info.clone());
            }
        }
        Fonts {
            bundled,
            installed: installed.fonts,
            book: LazyHash::new(book),
        }
    })
}

pub struct TypstWorld {
    source: Source,
}

impl TypstWorld {
    pub fn new(content: String) -> Self {
        let source = Source::detached(content);
        Self { source }
    }
}

impl World for TypstWorld {
    fn library(&self) -> &LazyHash<Library> {
        library()
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &fonts().book
    }

    fn main(&self) -> FileId {
        self.source.id()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.source.id() {
            Ok(self.source.clone())
        } else {
            Err(FileError::NotFound(id.vpath().as_rootless_path().into()))
        }
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id.vpath().as_rootless_path().as_os_str() == "anarlog-logo.svg" {
            return Ok(Bytes::new(WORDMARK));
        }
        Err(FileError::NotFound(id.vpath().as_rootless_path().into()))
    }

    fn font(&self, index: usize) -> Option<Font> {
        let fonts = fonts();
        match index.checked_sub(fonts.bundled.len()) {
            Some(index) => fonts.installed.get(index)?.get(),
            None => fonts.bundled.get(index).cloned(),
        }
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        let now = chrono::Local::now();
        Datetime::from_ymd_hms(
            now.year(),
            now.month().try_into().ok()?,
            now.day().try_into().ok()?,
            now.hour().try_into().ok()?,
            now.minute().try_into().ok()?,
            now.second().try_into().ok()?,
        )
    }
}
