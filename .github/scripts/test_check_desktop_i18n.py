#!/usr/bin/env python3

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from check_desktop_i18n import check

VIEW = r"""
const SAVED: &str = "Saved";

fn device() -> &'static str {
    if cfg!(target_os = "macos") { "This Mac" } else { "This computer" }
}

fn render(locale: &str, active: bool, cx: &App) {
    let tr = |msgid: &'static str| crate::i18n::t_for(locale, msgid);
    tr("Close Window");
    crate::i18n::t(
        "Long text that \
         continues on the next line",
        cx,
    );
    i18n::t_resolved(if active { "Pause" } else { "Resume" }, cx);
    i18n::t(SAVED, cx);
    i18n::t(device(), cx);
    i18n::tf("Hello {name}", &[("name", "Ada")], cx);
    let path = "skipped/icon.svg";
}

#[cfg(test)]
mod tests {
    fn only_in_tests(cx: &App) {
        crate::i18n::t("Only in tests", cx);
    }
}
"""

REFERENCED = [
    "Close Window",
    "Long text that continues on the next line",
    "Pause",
    "Resume",
    "Saved",
    "This Mac",
    "This computer",
    "Hello {name}",
    "Overlay only",
]


def po(language: str, entries: dict[str, str]) -> str:
    header = f'msgid ""\nmsgstr ""\n"Language: {language}\\n"\n'
    body = "".join(
        f'\nmsgid "{msgid}"\nmsgstr "{msgstr}"\n' for msgid, msgstr in entries.items()
    )
    return header + body


class DesktopI18nCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory()
        self.desktop = Path(self.temporary_directory.name)
        self.write(
            "src/i18n.rs",
            'pub const SUPPORTED_DISPLAY_LOCALES: &[&str] = &["en", "ko"];\n',
        )
        self.write(
            "src/product/locale.rs",
            'pub const LANGUAGES: &[(&str, &str)] = &[("en", "English"), ("ko", "Korean")];\n',
        )
        self.write(
            "src/view.rs", VIEW + 'fn overlay(cx: &App) { let _ = "Overlay only"; }\n'
        )
        self.write(
            "i18n_native_overlay.rs",
            "pub const NATIVE_MENU_OVERLAY: &[(&str, &[(&str, &str)])] = &[\n"
            '    ("ko", &[("Overlay only", "오버레이"), ("Removed string", "삭제됨")]),\n'
            "];\n",
        )
        self.write(
            "locales/ko/messages.po", po("ko", {"Hello {name}": "안녕하세요 {name}"})
        )

    def tearDown(self) -> None:
        self.temporary_directory.cleanup()

    def write(self, path: str, contents: str) -> None:
        target = self.desktop / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(contents, encoding="utf-8")

    def test_reports_display_ids_missing_from_the_english_source_catalog(self) -> None:
        self.write("locales/en/messages.po", po("en", {}))

        errors = check(self.desktop)

        missing = sorted(error.split("'")[1] for error in errors)
        self.assertEqual(missing, sorted(REFERENCED))

        self.write(
            "locales/en/messages.po", po("en", {msgid: msgid for msgid in REFERENCED})
        )
        self.assertEqual(check(self.desktop), [])

    def test_rejects_translations_that_change_placeholders(self) -> None:
        self.write(
            "locales/en/messages.po", po("en", {msgid: msgid for msgid in REFERENCED})
        )
        self.write(
            "locales/ko/messages.po", po("ko", {"Hello {name}": "안녕하세요 {이름}"})
        )

        self.assertEqual(
            check(self.desktop),
            [
                "ko translation of 'Hello {name}' has placeholders/tags "
                "([], []), expected (['name'], [])"
            ],
        )

    def test_rejects_display_locales_without_a_catalog(self) -> None:
        self.write(
            "locales/en/messages.po", po("en", {msgid: msgid for msgid in REFERENCED})
        )
        self.write(
            "src/product/locale.rs",
            'pub const LANGUAGES: &[(&str, &str)] = &[("en", "English"), ("ja", "Japanese")];\n',
        )

        self.assertEqual(
            check(self.desktop),
            ["language picker offers ja, which has no display catalog"],
        )


if __name__ == "__main__":
    unittest.main()
