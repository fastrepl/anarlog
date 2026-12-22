"""Judges titlebar-check.sh's checks.txt against what each build should show.

  verdict.py target <control|candidate> <checks.txt>          the target's verdict; exit 1 unless as expected
  verdict.py ab <control-dir> <candidate-dir>                  a Markdown A/B table of both runs' checks.txt
                                                               and build.txt; exit 1 unless both are as expected

Release check: the control is the previous stable release and the candidate its next rc.
Both already move the window from the press (#8878), so both are expected to pass everything.
"""

import pathlib
import sys

HARNESS = ["selftest-native-double-click"]
CHECKS = [
    "build-sha",
    # Note page, sidebar hidden.
    "drag",
    "zoom",
    "zoom-restore",
    "gutter-drag",
    "title-click",
    "title-type",
    "title-drag-select",
    "title-drag-select-unfocused",
    # Note page, sidebar shown.
    "sidebar-note-drag",
    "sidebar-note-zoom",
    "sidebar-note-zoom-restore",
    "sidebar-note-title-drag-select-unfocused",
    "sidebar-note-title-drag-select",
    "sidebar-top-row-drag",
    "sidebar-gutter-drag",
    # The note in its own window.
    "standalone-title-drag-select-unfocused",
    "standalone-title-drag-select",
    "standalone-drag",
    "standalone-zoom",
    "standalone-zoom-restore",
    # The note header's folder link, sidebar hidden.
    "breadcrumb-click",
    # A folder page, sidebar shown, then the sidebar toggle.
    "folder-drag",
    "folder-zoom",
    "folder-zoom-restore",
    "folder-name-drag-select",
    "sidebar-toggle-hide",
    "sidebar-toggle-show",
    # What's new, sidebar hidden.
    "whatsnew-drag",
    "whatsnew-zoom",
    "whatsnew-zoom-restore",
    # The top padding of pages with their own sidebar.
    "settings-top-drag",
    "settings-header-drag",
    "settings-providers-drag-select",
    "settings-tab-click",
    "settings-back-click",
    "contacts-top-drag",
    "automations-top-drag",
    "contacts-empty-top-drag",
    # A press on a control in the band must not move the window.
    "settings-button-no-drag",
    # A note with view tabs, which lead the header's actions (ANAR-96).
    "tabs-transcript-click",
    "tabs-title-place",
    "tabs-drag",
    "tabs-title-drag-select",
    "tabs-tab-no-drag",
    "tabs-summary-click",
    "tabs-standalone-transcript-click",
    "tabs-standalone-title-place",
    "tabs-standalone-drag",
    "tabs-standalone-title-drag-select",
    "tabs-standalone-summary-click",
]
INFO = set()


CONTROL_INFO = set()
# 2.0.21's drawer covers the note title, so these don't apply with the sidebar shown.
CANDIDATE_INFO = {
    "sidebar-note-title-drag-select-unfocused",
    "sidebar-note-title-drag-select",
}
# Window drags from title-bar space, which main's move trails by one step.
DRAGS = {
    "drag",
    "gutter-drag",
    "sidebar-note-drag",
    "sidebar-top-row-drag",
    "sidebar-gutter-drag",
    "standalone-drag",
    "folder-drag",
    "whatsnew-drag",
    "settings-top-drag",
    "contacts-top-drag",
    "automations-top-drag",
    "contacts-empty-top-drag",
    "tabs-drag",
    "tabs-standalone-drag",
}


def expected(target, name):
    info = CONTROL_INFO if target == "control" else CANDIDATE_INFO
    if name in INFO or name in info:
        return "INFO"
    return "PASS"


def matches(target, name, status):
    return expected(target, name) == "INFO" or status == expected(target, name)


def load(path):
    results = {}
    path = pathlib.Path(path)
    if path.is_file():
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            status, _, rest = line.partition(" ")
            name = rest.split(":", 1)[0]
            if status in ("PASS", "FAIL", "SKIP") and name:
                results[name] = status
    return results


def judge(target, results):
    deviations = [
        f"{name}: {results.get(name, 'MISSING')}, expected {expected(target, name)}"
        for name in CHECKS
        if not matches(target, name, results.get(name, "MISSING"))
    ]
    judged = [name for name in CHECKS if expected(target, name) != "INFO"]
    headline = (
        f"{target}: as expected ({len(judged)} judged checks)"
        if not deviations
        else f"{target}: NOT as expected ({len(deviations)} of {len(judged)} judged checks)"
    )
    return headline, deviations


def build_line(directory):
    path = pathlib.Path(directory) / "build.txt"
    return (
        path.read_text(encoding="utf-8").strip() if path.is_file() else "no build.txt"
    )


def main():
    if sys.argv[1] == "target":
        target, path = sys.argv[2], sys.argv[3]
        results = load(path)
        headline, deviations = judge(target, results)
        print(headline)
        for line in deviations:
            print(f"  deviation {line}")
        for name in HARNESS:
            print(f"  harness {name}: {results.get(name, 'MISSING')}")
        for name in CHECKS:
            if expected(target, name) == "INFO":
                print(f"  informational {name}: {results.get(name, 'MISSING')}")
        sys.exit(1 if deviations else 0)

    control_dir, candidate_dir = sys.argv[2], sys.argv[3]
    control = load(pathlib.Path(control_dir) / "checks.txt")
    candidate = load(pathlib.Path(candidate_dir) / "checks.txt")
    control_headline, control_deviations = judge("control", control)
    candidate_headline, candidate_deviations = judge("candidate", candidate)
    ok = not control_deviations and not candidate_deviations
    print(f"## Title-bar A/B: {'as expected' if ok else 'NOT as expected'}")
    print()
    print(f"- **{candidate_headline}**")
    print(f"- **{control_headline}**")
    print(f"- control build: {build_line(control_dir)}")
    print(f"- candidate build: {build_line(candidate_dir)}")
    print()
    print("| check | control (expected) | candidate (expected) |")
    print("| --- | --- | --- |")
    mark = lambda target, name, got: f"{got} ({expected(target, name)})" + (
        "" if matches(target, name, got) else " ⚠️"
    )
    for name in HARNESS + CHECKS:
        got_control = control.get(name, "MISSING")
        got_candidate = candidate.get(name, "MISSING")
        if name in HARNESS:
            print(f"| {name} (harness) | {got_control} | {got_candidate} |")
        else:
            print(
                f"| {name} | {mark('control', name, got_control)} | {mark('candidate', name, got_candidate)} |"
            )
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
