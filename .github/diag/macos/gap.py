"""Reads an AX dump of a window (titlebar-check.sh ax_dump) and finds the title-bar row's parts.

gap.py point <dump.tsv> [main|sidebar]  logs the row's elements and gaps, then POINT x y gap-width row-height
                                        for the largest empty gap: right of the note title when the row
                                        has one; "main" keeps to the main pane right of an open sidebar,
                                        "sidebar" to the sidebar's top row right of its toggle
gap.py gutter <dump.tsv>                POINT x y for the gap just right of the green traffic light
gap.py top <dump.tsv>                   POINT x y in the largest empty gap 12 points below the window's top,
                                        right of where any sidebar can reach (400 points)
gap.py title <dump.tsv>                 TITLE x y w h focused=<0|1> value=<...> selected=<...>
gap.py field <dump.tsv> <value>         FIELD x y w h ... for the first text field whose value is <value>
gap.py placeholder <dump.tsv> <text>    FIELD x y w h ... for the first text field whose placeholder starts with <text>
gap.py element <dump.tsv> <label>       ELEMENT x y w h for the first element named or described <label>
gap.py row <dump.tsv> <text>            ROW x y w h for the first button whose description contains text
gap.py tab <dump.tsv> <label>           TAB x y w h value=<...> for the first element named or described <label>
                                        in the title-bar row
"""

import sys

SEEDED_TITLE = "Weekly product sync"
LIGHTS = ("AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton")


def load(path):
    window, rows = None, []
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            parts = line.rstrip("\n").split("\t")
            if parts[0] == "window" and len(parts) >= 5:
                window = tuple(float(v) for v in parts[1:5])
                continue
            if len(parts) < 12:
                continue
            try:
                x, y, w, h = (float(v) for v in parts[6:10])
            except ValueError:
                continue
            rows.append(
                {
                    "i": parts[0],
                    "role": parts[1],
                    "subrole": parts[2],
                    "desc": parts[3],
                    "name": parts[4],
                    "value": parts[5],
                    "x": x,
                    "y": y,
                    "w": w,
                    "h": h,
                    "focused": parts[10],
                    "selected": parts[11],
                    "placeholder": parts[12] if len(parts) > 12 else "",
                }
            )
    if window is None:
        sys.exit("no window line in the dump")
    return window, rows


def describe(e):
    label = " | ".join(v for v in (e["desc"], e["name"], e["value"]) if v)
    return f"#{e['i']} {e['role']}/{e['subrole']} '{label}' x={e['x']:.0f} y={e['y']:.0f} w={e['w']:.0f} h={e['h']:.0f}"


def title(rows):
    inputs = [e for e in rows if e["role"] in ("AXTextField", "AXTextArea")]
    fields = [e for e in inputs if "title" in (e["desc"] + " " + e["name"]).lower()]
    fields = fields or [e for e in inputs if e["value"].startswith(SEEDED_TITLE)]
    fields.sort(key=lambda e: e["y"])
    return fields[0] if fields else None


def row_height(window, rows):
    lights = [e for e in rows if e["subrole"] in LIGHTS]
    if lights:
        centre = lights[0]["y"] + lights[0]["h"] / 2 - window[1]
        if 15 <= centre <= 45:
            return round(2 * centre), lights
    return 46, lights


def sidebar_right(window, rows):
    """The open sidebar's right edge: its "Workspace" group, else its folder list's."""
    wx, _, ww, _ = window
    for label, pad in (("Workspace", 0), ("Folders", 8)):
        for e in rows:
            if (
                e["role"] in ("AXGroup", "AXList")
                and label in (e["name"], e["desc"])
                and abs(e["x"] - wx) <= 24
                and e["w"] < ww * 0.6
            ):
                return e["x"] + e["w"] + pad, f"{label} {describe(e)}"
    return None, "no sidebar"


def band(window, rows, height, quiet=False):
    wx, wy, ww, wh = window
    found = []
    for e in rows:
        if e["w"] <= 0 or e["h"] <= 0 or e["role"] == "AXWindow":
            continue
        centre = e["y"] + e["h"] / 2 - wy
        if not 0 < centre < height:
            continue
        container = e["h"] > height + 4 or e["w"] > ww * 0.6
        if not quiet:
            print(
                f"  in row{' (container, ignored)' if container else ''}: {describe(e)}"
            )
        if not container:
            found.append(e)
    return found


def gutter(window, rows):
    wx, wy, ww, wh = window
    height, lights = row_height(window, rows)
    green = [
        e for e in lights if e["subrole"] in ("AXFullScreenButton", "AXZoomButton")
    ]
    if not green:
        sys.exit("no green traffic light in the dump")
    g = max(green, key=lambda e: e["x"])
    right = g["x"] + g["w"]
    inside = lambda e: e["x"] >= g["x"] and e["x"] + e["w"] <= right
    after = [
        e
        for e in band(window, rows, height)
        if e not in lights and not inside(e) and e["x"] + e["w"] > right
    ]
    nxt = min((max(e["x"], right) for e in after), default=wx + 76)
    print(f"  green light {describe(g)}; next element starts at x={nxt:.0f}")
    if nxt - right < 2:
        sys.exit(f"no gap right of the green light (x={right:.0f}..{nxt:.0f})")
    x, y = int(right + max(1, (nxt - right) // 2)), round(g["y"] + g["h"] / 2)
    print(
        f"  gap x={right:.0f}..{nxt:.0f}; point ({x}, {y}), window-relative ({x - wx:.0f}, {y - wy:.0f})"
    )
    print(f"POINT {x} {y} {nxt - right:.0f} {height}")


def top(window, rows):
    """A point in the pane's top padding: 12 points down, clear of every element there."""
    wx, wy, ww, wh = window
    y = wy + 12
    lo, hi = wx + min(400, ww * 0.4), wx + ww - 8
    spans = []
    for e in rows:
        if e["w"] <= 0 or e["h"] <= 0 or not e["y"] <= y <= e["y"] + e["h"]:
            continue
        if e["w"] >= ww * 0.6 or e["h"] >= wh * 0.6:
            print(f"  at y={y:.0f} (container, ignored): {describe(e)}")
            continue
        print(f"  at y={y:.0f}: {describe(e)}")
        spans.append((e["x"], e["x"] + e["w"]))
    gaps, cursor = [], lo
    for start, end in sorted(spans):
        if start > cursor:
            gaps.append((cursor, min(start, hi)))
        cursor = max(cursor, end)
    if hi > cursor:
        gaps.append((cursor, hi))
    gaps = [(a, b) for a, b in gaps if b - a >= 8]
    if not gaps:
        sys.exit(f"no empty gap at y={y:.0f} between x={lo:.0f} and x={hi:.0f}")
    a, b = max(gaps, key=lambda g: g[1] - g[0])
    x = round((a + b) / 2)
    print(
        f"  chosen gap x={a:.0f}..{b:.0f} at y={y:.0f}; point ({x}, {y:.0f}), window-relative ({x - wx:.0f}, 12)"
    )
    print(f"POINT {x} {y:.0f} {b - a:.0f} 12")


def point(window, rows, mode=None):
    wx, wy, ww, wh = window
    height, lights = row_height(window, rows)
    print(
        f"window x={wx:.0f} y={wy:.0f} w={ww:.0f} h={wh:.0f}; title-bar row y={wy:.0f}..{wy + height:.0f} (height {height}, from the traffic lights' centre)"
    )
    row = band(window, rows, height)
    left = max((e["x"] + e["w"] for e in lights), default=wx + 76)
    right = wx + ww
    spans = sorted(
        (max(e["x"], left), e["x"] + e["w"]) for e in row if e["x"] + e["w"] > left
    )
    gaps, cursor = [], left
    for start, end in spans:
        if start > cursor:
            gaps.append((cursor, start))
        cursor = max(cursor, end)
    if right > cursor:
        gaps.append((cursor, right))
    for a, b in gaps:
        print(f"  gap x={a:.0f}..{b:.0f} width {b - a:.0f}")
    if mode in ("main", "sidebar"):
        edge, found = sidebar_right(window, rows)
        print(f"  sidebar: {found}" + (f"; right edge x={edge:.0f}" if edge else ""))
        if mode == "main":
            lo, hi = (edge or left), right
        else:
            if edge is None:
                sys.exit("no open sidebar in the dump")
            toggle = [e for e in row if "Hide sidebar" in (e["name"], e["desc"])]
            lo = max([left] + [e["x"] + e["w"] for e in toggle])
            hi = edge
        gaps = [
            (max(a, lo), min(b, hi)) for a, b in gaps if min(b, hi) - max(a, lo) > 0
        ]
        print(
            f"  keeping x={lo:.0f}..{hi:.0f} ({mode}): "
            + ", ".join(f"{a:.0f}..{b:.0f}" for a, b in gaps)
        )
    field = title(row)
    candidates = gaps
    if field:
        print(
            f"  the note title is in the row: {describe(field)}; picking among gaps right of it"
        )
        candidates = [g for g in gaps if g[0] >= field["x"]] or gaps
    else:
        print("  no note title in the row; picking the largest gap in the row")
    if not candidates:
        sys.exit("no gap in the title-bar row")
    a, b = max(candidates, key=lambda g: g[1] - g[0])
    if b - a < 8:
        sys.exit(f"the largest gap x={a:.0f}..{b:.0f} is narrower than 8 points")
    x, y = round((a + b) / 2), round(wy + height / 2)
    print(
        f"  chosen gap x={a:.0f}..{b:.0f} (width {b - a:.0f}); point ({x}, {y}), window-relative ({x - wx:.0f}, {y - wy:.0f})"
    )
    print(f"POINT {x} {y} {b - a:.0f} {height}")


def line(kind, e):
    return f"{kind} {e['x']:.0f} {e['y']:.0f} {e['w']:.0f} {e['h']:.0f} focused={e['focused']} value={e['value']} selected={e['selected']}"


def main():
    command, path = sys.argv[1], sys.argv[2]
    window, rows = load(path)
    if command == "point":
        point(window, rows, sys.argv[3] if len(sys.argv) > 3 else None)
    elif command == "gutter":
        gutter(window, rows)
    elif command == "top":
        top(window, rows)
    elif command == "title":
        field = title(rows)
        if not field:
            sys.exit("no title field")
        print(line("TITLE", field))
    elif command == "field":
        fields = [
            e
            for e in rows
            if e["role"] in ("AXTextField", "AXTextArea") and e["value"] == sys.argv[3]
        ]
        if not fields:
            sys.exit(f"no text field with the value {sys.argv[3]!r}")
        print(line("FIELD", min(fields, key=lambda e: e["y"])))
    elif command == "placeholder":
        fields = [
            e
            for e in rows
            if e["role"] in ("AXTextField", "AXTextArea")
            and e["placeholder"].startswith(sys.argv[3])
            and e["w"] > 0
        ]
        if not fields:
            sys.exit(f"no text field with a placeholder starting {sys.argv[3]!r}")
        print(line("FIELD", min(fields, key=lambda e: e["y"])))
    elif command == "element":
        for e in rows:
            if sys.argv[3] in (e["name"], e["desc"]) and e["w"] > 0 and e["h"] > 0:
                print(
                    f"ELEMENT {e['x']:.0f} {e['y']:.0f} {e['w']:.0f} {e['h']:.0f} {describe(e)}"
                )
                return
        sys.exit(f"no element named {sys.argv[3]!r}")
    elif command == "tab":
        height, _ = row_height(window, rows)
        for e in rows:
            centre = e["y"] + e["h"] / 2 - window[1]
            if (
                sys.argv[3] in (e["name"], e["desc"])
                and e["w"] > 0
                and 0 < centre < height
            ):
                print(
                    f"TAB {e['x']:.0f} {e['y']:.0f} {e['w']:.0f} {e['h']:.0f} value={e['value']} {describe(e)}"
                )
                return
        sys.exit(f"no element named {sys.argv[3]!r} in the title-bar row")
    elif command == "row":
        prefix = sys.argv[3]
        for e in rows:
            if e["role"] == "AXButton" and prefix in e["desc"]:
                print(
                    f"ROW {e['x']:.0f} {e['y']:.0f} {e['w']:.0f} {e['h']:.0f} {describe(e)}"
                )
                return
        sys.exit(f"no row containing {prefix}")


if __name__ == "__main__":
    main()
