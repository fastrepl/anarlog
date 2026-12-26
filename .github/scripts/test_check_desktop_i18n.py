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

    def test_resolves_only_bindings_in_scope_at_the_call_and_initializer(
        self,
    ) -> None:
        self.write(
            "locales/en/messages.po", po("en", {msgid: msgid for msgid in REFERENCED})
        )
        self.write(
            "src/scoped.rs",
            "fn scoped(cx: &App) {\n"
            '    let label = "Saved";\n'
            '    { let label = "Internal"; }\n'
            "    i18n::t(label, cx);\n"
            '    let key = "Missing";\n'
            "    let text = key;\n"
            '    let key = "Saved";\n'
            "    i18n::t(text, cx);\n"
            '    let block = { let inner = "Inner"; inner };\n'
            "    i18n::t(block, cx);\n"
            "}\n",
        )

        self.assertEqual(
            check(self.desktop),
            [
                "missing from locales/en/messages.po: 'Inner' (src/scoped.rs:10)",
                "missing from locales/en/messages.po: 'Missing' (src/scoped.rs:8)",
            ],
        )

    def test_rejects_plural_entries_and_rich_tags_the_renderer_shows_raw(
        self,
    ) -> None:
        tagged = {
            "<0>Plan</0>": "</0>플랜<0>",
            "<0>A</0> <1>B</1>": "<0>가<1>나</0></1>",
            "<0>C</0> and <1>D</1>": "<0>다<1>라</1></0>",
            "<0>E</0> or <1>F</1>": "<1>마</1> <0>바</0>",
        }
        self.write(
            "locales/en/messages.po",
            po(
                "en",
                {msgid: msgid for msgid in REFERENCED}
                | {msgid: msgid for msgid in tagged},
            ),
        )
        ko = self.desktop / "locales/ko/messages.po"
        self.write(
            "locales/ko/messages.po",
            po("ko", tagged)
            + '\nmsgid "Hello {name}"\nmsgid_plural "Hello {name}"\nmsgstr[0] "안녕하세요 {name}"\n',
        )

        self.assertEqual(
            check(self.desktop),
            [f"{ko}: msgctxt or plural entry 'Hello {{name}}' is ignored by build.rs"]
            + [
                f"ko translation of {msgid!r} has unpaired, crossing or nested rich tags"
                for msgid in list(tagged)[:3]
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
