use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

mod i18n_native_overlay;

const LOCALES_DIR: &str = "locales";

fn main() {
    #[cfg(target_os = "macos")]
    swift_rs::SwiftLinker::new("14.2")
        .with_package("local-llm-swift", "swift/local-llm-swift")
        .link();
    // Exported weak C++ symbols (mostly MLX) each cost dyld a lookup across every loaded image.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbol,_main");
        println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbol,__mh_execute_header");
    }
    let source = "../../packages/design-system/src/tokens.css";
    println!("cargo:rerun-if-changed={source}");
    let css = fs::read_to_string(source).expect("design system tokens");
    let mut dark = false;
    let mut light = BTreeMap::new();
    let mut night = BTreeMap::new();
    for line in css.lines().map(str::trim) {
        if line == ".dark {" {
            dark = true;
        }
        let Some((name, value)) = line
            .strip_prefix("--")
            .and_then(|line| line.split_once(':'))
        else {
            continue;
        };
        if name == "radius" || value.contains("rgba") {
            continue;
        }
        let channels: Vec<f32> = value
            .trim()
            .trim_end_matches(';')
            .split_whitespace()
            .map(|part| part.trim_end_matches('%').parse().expect("HSL channel"))
            .collect();
        assert_eq!(channels.len(), 3, "Unsupported token {name}");
        let value = format!(
            "gpui::hsla({:?}, {:?}, {:?}, 1.0)",
            channels[0] / 360.0,
            channels[1] / 100.0,
            channels[2] / 100.0
        );
        if dark {
            night.insert(name.replace('-', "_"), value);
        } else {
            light.insert(name.replace('-', "_"), value);
        }
    }
    assert_eq!(
        light.keys().collect::<Vec<_>>(),
        night.keys().collect::<Vec<_>>()
    );
    let mut output = String::from("#[derive(Clone, Copy)]\npub struct Theme {\n");
    for key in light.keys() {
        output.push_str(&format!("pub {key}: gpui::Hsla,\n"));
    }
    output.push_str("}\nimpl Theme {\n");
    for (name, values) in [("light", light), ("dark", night)] {
        output.push_str(&format!("pub fn {name}() -> Self {{ Self {{\n"));
        for (key, value) in values {
            output.push_str(&format!("{key}: {value},\n"));
        }
        output.push_str("} }\n");
    }
    output.push_str("}\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("tokens.rs"),
        output,
    )
    .expect("generated palette");
    bundle_changelog();
    bundle_i18n_catalogs();
    emit_git_sha();
}

/// About's SHA: `ANARLOG_GIT_SHA` when set, else the checkout's short commit, else "unknown".
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the build machine, not in the app"
)]
fn emit_git_sha() {
    println!("cargo:rerun-if-env-changed=ANARLOG_GIT_SHA");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    let sha = env::var("ANARLOG_GIT_SHA")
        .ok()
        .filter(|sha| !sha.trim().is_empty())
        .or_else(|| git(&["rev-parse", "--short", "HEAD"]))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=ANARLOG_GIT_SHA={sha}");
    // Re-run when the checkout moves. Missing paths are skipped: cargo would re-run every build.
    let mut paths = vec![
        git(&["rev-parse", "--git-path", "HEAD"]),
        git(&["rev-parse", "--git-path", "packed-refs"]),
    ];
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        paths.push(git(&["rev-parse", "--git-path", &reference]));
    }
    for path in paths.into_iter().flatten() {
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

/// Shipping's changelog Vite plugin: the newest stable release notes ship with the app.
fn bundle_changelog() {
    let directory = "../../packages/changelog/content/desktop";
    println!("cargo:rerun-if-changed={directory}");
    let latest = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let version = name.strip_suffix(".md")?.to_owned();
            let parts = version
                .split('.')
                .map(|part| part.parse::<u64>().ok())
                .collect::<Option<Vec<_>>>()?;
            (parts.len() == 3).then_some((parts, version))
        })
        .max();
    let (version, content) = latest.map_or_else(Default::default, |(_, version)| {
        let content = fs::read_to_string(format!("{directory}/{version}.md")).unwrap_or_default();
        (version, content)
    });
    println!("cargo:rustc-env=ANLG_CHANGELOG_VERSION={version}");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("changelog.md"),
        content,
    )
    .expect("bundled changelog");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoField {
    None,
    MsgCtxt,
    MsgId,
    MsgIdPlural,
    MsgStr,
}

fn unescape_po(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn strip_po_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or_else(|| panic!("expected quoted PO string, got: {trimmed}"))
}

fn parse_po(contents: &str) -> BTreeMap<String, String> {
    let mut entries = BTreeMap::new();
    let mut field = PoField::None;
    let mut msgid: Option<String> = None;
    let mut msgstr: Option<String> = None;
    let mut has_context = false;
    let mut has_plural = false;
    let mut fuzzy = false;

    let flush = |entries: &mut BTreeMap<String, String>,
                 msgid: &mut Option<String>,
                 msgstr: &mut Option<String>,
                 has_context: &mut bool,
                 has_plural: &mut bool,
                 fuzzy: &mut bool| {
        if let (Some(id), Some(str_val)) = (msgid.take(), msgstr.take())
            && !*fuzzy
            && !*has_context
            && !*has_plural
            && !id.is_empty()
        {
            entries.insert(id, str_val);
        }
        *msgid = None;
        *msgstr = None;
        *has_context = false;
        *has_plural = false;
        *fuzzy = false;
    };

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(
                &mut entries,
                &mut msgid,
                &mut msgstr,
                &mut has_context,
                &mut has_plural,
                &mut fuzzy,
            );
            field = PoField::None;
            continue;
        }
        if let Some(flags) = line.strip_prefix("#,") {
            if field == PoField::MsgStr {
                flush(
                    &mut entries,
                    &mut msgid,
                    &mut msgstr,
                    &mut has_context,
                    &mut has_plural,
                    &mut fuzzy,
                );
                field = PoField::None;
            }
            if flags.split(',').any(|flag| flag.trim() == "fuzzy") {
                fuzzy = true;
            }
            continue;
        }
        if line.starts_with('#') {
            if field == PoField::MsgStr {
                flush(
                    &mut entries,
                    &mut msgid,
                    &mut msgstr,
                    &mut has_context,
                    &mut has_plural,
                    &mut fuzzy,
                );
                field = PoField::None;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("msgctxt ") {
            flush(
                &mut entries,
                &mut msgid,
                &mut msgstr,
                &mut has_context,
                &mut has_plural,
                &mut fuzzy,
            );
            let _ = strip_po_quotes(rest);
            has_context = true;
            field = PoField::MsgCtxt;
        } else if let Some(rest) = line.strip_prefix("msgid_plural ") {
            let _ = strip_po_quotes(rest);
            has_plural = true;
            field = PoField::MsgIdPlural;
        } else if let Some(rest) = line.strip_prefix("msgid ") {
            if msgid.is_some() {
                flush(
                    &mut entries,
                    &mut msgid,
                    &mut msgstr,
                    &mut has_context,
                    &mut has_plural,
                    &mut fuzzy,
                );
            }
            msgid = Some(unescape_po(strip_po_quotes(rest)));
            field = PoField::MsgId;
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            msgstr = Some(unescape_po(strip_po_quotes(rest)));
            field = PoField::MsgStr;
        } else if line.starts_with("msgstr[") {
            has_plural = true;
            field = PoField::MsgIdPlural;
        } else if line.starts_with('"') && line.ends_with('"') {
            let chunk = unescape_po(&line[1..line.len() - 1]);
            match field {
                PoField::MsgId => {
                    if let Some(id) = &mut msgid {
                        id.push_str(&chunk);
                    }
                }
                PoField::MsgStr => {
                    if let Some(val) = &mut msgstr {
                        val.push_str(&chunk);
                    }
                }
                PoField::MsgCtxt | PoField::MsgIdPlural => {}
                PoField::None => panic!("unexpected PO continuation string: {line}"),
            }
        } else {
            panic!("unsupported PO line: {line}");
        }
    }

    flush(
        &mut entries,
        &mut msgid,
        &mut msgstr,
        &mut has_context,
        &mut has_plural,
        &mut fuzzy,
    );
    entries
}

/// Compiles all `.po` catalogs in `LOCALES_DIR` into a deduplicated, gzip-compressed binary
/// table (`$OUT_DIR/i18n_catalogs.bin.gz`).
fn bundle_i18n_catalogs() {
    println!("cargo:rerun-if-changed={LOCALES_DIR}");
    let mut po_paths = BTreeMap::new();
    for entry in fs::read_dir(LOCALES_DIR).expect("i18n locales directory") {
        let entry = entry.expect("locale entry");
        if !entry.file_type().expect("locale file type").is_dir() {
            continue;
        }
        let locale = entry
            .file_name()
            .into_string()
            .expect("UTF-8 locale directory name");
        let po_path = entry.path().join("messages.po");
        if po_path.is_file() {
            po_paths.insert(locale, po_path);
        }
    }
    assert!(
        po_paths.contains_key("en"),
        "expected English catalog in {LOCALES_DIR}"
    );

    let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut all_msgids = BTreeSet::new();
    for (locale, po_path) in &po_paths {
        println!("cargo:rerun-if-changed={}", po_path.display());
        let contents = fs::read_to_string(po_path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", po_path.display()));
        let entries = parse_po(&contents);
        for msgid in entries.keys() {
            all_msgids.insert(msgid.clone());
        }
        catalogs.insert(locale.clone(), entries);
    }

    // Merge GPUI-owned native menu/tray translations for entries missing or empty in `.po` files.
    for &(locale, entries) in i18n_native_overlay::NATIVE_MENU_OVERLAY {
        let catalog = catalogs
            .get_mut(locale)
            .unwrap_or_else(|| panic!("unknown native i18n overlay locale: {locale}"));
        for &(msgid, msgstr) in entries {
            all_msgids.insert(msgid.to_owned());
            if catalog.get(msgid).is_none_or(String::is_empty) && !msgstr.is_empty() {
                catalog.insert(msgid.to_owned(), msgstr.to_owned());
            }
        }
    }

    let msgids: Vec<String> = all_msgids.into_iter().collect();
    let msgid_indices: BTreeMap<&str, u32> = msgids
        .iter()
        .enumerate()
        .map(|(index, msgid)| {
            (
                msgid.as_str(),
                u32::try_from(index).expect("msgid count fits in u32"),
            )
        })
        .collect();

    assert!(catalogs.contains_key("en"), "en catalog");

    let mut raw = Vec::new();
    raw.extend_from_slice(b"ANLG");
    raw.extend_from_slice(&1u32.to_le_bytes());
    raw.extend_from_slice(
        &u32::try_from(msgids.len())
            .expect("msgid count fits in u32")
            .to_le_bytes(),
    );
    raw.extend_from_slice(
        &u32::try_from(catalogs.len())
            .expect("locale count fits in u32")
            .to_le_bytes(),
    );

    for msgid in &msgids {
        let bytes = msgid.as_bytes();
        raw.extend_from_slice(
            &u32::try_from(bytes.len())
                .expect("msgid len fits in u32")
                .to_le_bytes(),
        );
        raw.extend_from_slice(bytes);
    }

    for (locale, entries) in &catalogs {
        let mut sparse: Vec<(u32, &str)> = Vec::new();
        for (msgid, msgstr) in entries {
            if msgstr.is_empty() {
                continue;
            }
            let keep = if locale == "en" {
                msgstr != msgid
            } else {
                // Keep explicit non-empty translations even when identical to English (e.g. French
                // "Notifications") so resolved-language metadata reports the catalog locale.
                true
            };
            if keep {
                sparse.push((msgid_indices[msgid.as_str()], msgstr.as_str()));
            }
        }
        sparse.sort_unstable_by_key(|(index, _)| *index);

        let locale_bytes = locale.as_bytes();
        raw.extend_from_slice(
            &u16::try_from(locale_bytes.len())
                .expect("locale len fits in u16")
                .to_le_bytes(),
        );
        raw.extend_from_slice(
            &u32::try_from(sparse.len())
                .expect("sparse entry count fits in u32")
                .to_le_bytes(),
        );
        raw.extend_from_slice(locale_bytes);
        for (index, msgstr) in sparse {
            let bytes = msgstr.as_bytes();
            raw.extend_from_slice(&index.to_le_bytes());
            raw.extend_from_slice(
                &u32::try_from(bytes.len())
                    .expect("msgstr len fits in u32")
                    .to_le_bytes(),
            );
            raw.extend_from_slice(bytes);
        }
    }

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(&raw)
        .expect("compress i18n catalog table");
    let compressed = encoder.finish().expect("finish i18n catalog compression");

    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("i18n_catalogs.bin.gz"),
        compressed,
    )
    .expect("write compiled i18n catalogs");
}
