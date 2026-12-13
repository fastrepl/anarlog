"""Reads an AX dump of the main window (titlebar-check.sh ax_dump) and finds the title-bar row's parts.

gap.py point <dump.tsv>          logs the row's elements and gaps, then POINT x y gap-width row-height
gap.py title <dump.tsv>          TITLE x y w h focused=<0|1> value=<...> selected=<...>
gap.py row <dump.tsv> <prefix>   ROW x y w h for the first button whose description starts with prefix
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


def point(window, rows):
    wx, wy, ww, wh = window
    height, lights = row_height(window, rows)
    print(
        f"window x={wx:.0f} y={wy:.0f} w={ww:.0f} h={wh:.0f}; title-bar row y={wy:.0f}..{wy + height:.0f} (height {height}, from the traffic lights' centre)"
    )
    band = []
    for e in rows:
        if e["w"] <= 0 or e["h"] <= 0 or e["role"] == "AXWindow":
            continue
        centre = e["y"] + e["h"] / 2 - wy
        if not 0 < centre < height:
            continue
        container = e["h"] > height + 4 or e["w"] > ww * 0.6
        print(f"  in row{' (container, ignored)' if container else ''}: {describe(e)}")
        if not container:
            band.append(e)
    left = max((e["x"] + e["w"] for e in lights), default=wx + 76)
    right = wx + ww
    spans = sorted(
        (max(e["x"], left), e["x"] + e["w"]) for e in band if e["x"] + e["w"] > left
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
    field = title(band)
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
    x, y = round((a + b) / 2), round(wy + height / 2)
    print(
        f"  chosen gap x={a:.0f}..{b:.0f} (width {b - a:.0f}); point ({x}, {y}), window-relative ({x - wx:.0f}, {y - wy:.0f})"
    )
    print(f"POINT {x} {y} {b - a:.0f} {height}")


def main():
    command, path = sys.argv[1], sys.argv[2]
    window, rows = load(path)
    if command == "point":
        point(window, rows)
    elif command == "title":
        field = title(rows)
        if not field:
            sys.exit("no title field")
        print(
            f"TITLE {field['x']:.0f} {field['y']:.0f} {field['w']:.0f} {field['h']:.0f} focused={field['focused']} value={field['value']} selected={field['selected']}"
        )
    elif command == "row":
        prefix = sys.argv[3]
        for e in rows:
            if e["role"] == "AXButton" and e["desc"].startswith(prefix):
                print(
                    f"ROW {e['x']:.0f} {e['y']:.0f} {e['w']:.0f} {e['h']:.0f} {describe(e)}"
                )
                return
        sys.exit(f"no row starting with {prefix}")


if __name__ == "__main__":
    main()
