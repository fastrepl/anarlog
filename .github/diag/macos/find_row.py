"""Finds the row-sized element whose name or description contains a text in an ax_dump TSV.

  find_row.py <dump.tsv> <text>   ROW x y w h role | label
"""

import sys


def main():
    path, text = sys.argv[1], sys.argv[2]
    rows = []
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            parts = line.rstrip("\n").split("\t")
            if parts[0] == "window" or len(parts) < 12:
                continue
            try:
                x, y, w, h = (float(v) for v in parts[6:10])
            except ValueError:
                continue
            label = parts[3] + " | " + parts[4]
            if text in label and w > 0 and 12 <= h <= 90:
                rows.append((x, y, w, h, parts[1], label))
    if not rows:
        sys.exit(f"no row-sized element like {text!r}")
    x, y, w, h, role, label = max(rows, key=lambda r: r[2] * r[3])
    print(f"ROW {x:.0f} {y:.0f} {w:.0f} {h:.0f} {role} | {label}")


if __name__ == "__main__":
    main()
