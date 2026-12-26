use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};

use chrono::{Datelike, Timelike};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::syntax::{FileId, Source};
use typst::text::{Font, FontBook, FontInfo};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};

pub(super) const CHINESE_FONTS: [&str; 4] = [
    "Microsoft YaHei",
    "PingFang SC",
    "Noto Sans CJK SC",
    "Noto Sans SC",
];

static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
static FONTS: OnceLock<Fonts> = OnceLock::new();

static WORDMARK: &[u8] = include_bytes!("../../assets/anarlog-logo.svg");

struct Fonts {
    bundled: Vec<Font>,
    installed: Vec<(PathBuf, u32)>,
    book: LazyHash<FontBook>,
}

fn library() -> &'static LazyHash<Library> {
    LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

fn installed_chinese_fonts() -> Vec<(PathBuf, u32, FontInfo)> {
    let mut system = fontdb::Database::new();
    system.load_system_fonts();
    let mut fonts: Vec<_> = system
        .faces()
        .filter(|face| {
            face.families
                .iter()
                .any(|(family, _)| CHINESE_FONTS.contains(&family.as_str()))
        })
        .filter_map(|face| {
            let fontdb::Source::File(path) = &face.source else {
                return None;
            };
            let info = system.with_face_data(face.id, FontInfo::new)??;
            Some((path.clone(), face.index, info))
        })
        .collect();
    fonts.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    fonts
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
        let mut installed = Vec::new();
        for (path, index, info) in installed_chinese_fonts() {
            book.push(info);
            installed.push((path, index));
        }
        Fonts {
            bundled,
            installed,
            book: LazyHash::new(book),
        }
    })
}

pub struct TypstWorld {
    source: Source,
    installed: Vec<OnceLock<Option<Font>>>,
    files: Mutex<HashMap<&'static PathBuf, Bytes>>,
}

impl TypstWorld {
    pub fn new(content: String) -> Self {
        Self {
            source: Source::detached(content),
            installed: vec![OnceLock::new(); fonts().installed.len()],
            files: Mutex::default(),
        }
    }

    fn installed_font(&self, index: usize) -> Option<Font> {
        let (path, face) = fonts().installed.get(index)?;
        self.installed[index]
            .get_or_init(|| {
                let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
                let data = match files.get(path) {
                    Some(data) => data.clone(),
                    None => {
                        let data = Bytes::new(std::fs::read(path).ok()?);
                        files.insert(path, data.clone());
                        data
                    }
                };
                Font::new(data, *face)
            })
            .clone()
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
        let bundled = &fonts().bundled;
        match index.checked_sub(bundled.len()) {
            Some(index) => self.installed_font(index),
            None => bundled.get(index).cloned(),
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
