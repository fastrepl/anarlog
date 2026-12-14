"""Judges the candidate's diag log lines written while a context menu was held open.

  live.py <app.log> <from-ms> <to-ms>   PASS|FAIL ticks N, renders N, menu open/closed, hangs
"""

import sys


def main():
    path, start, end = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    ticks, renders, hangs, menu = 0, 0, [], []
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            parts = line.split()
            if len(parts) < 3 or parts[0] != "diag":
                continue
            try:
                at = int(parts[2])
            except ValueError:
                continue
            if parts[1] == "tick" and start <= at <= end:
                ticks += 1
            elif parts[1] == "render" and start <= at <= end:
                renders += 1
            elif parts[1] == "hang" and start <= at <= end + 5000:
                hangs.append(" ".join(parts[3:]))
            elif parts[1] in ("menu-open", "menu-closed"):
                menu.append(f"{parts[1]}@{at - start:+d}ms")
    seconds = (end - start) / 1000
    ok = ticks >= 3 * seconds and renders >= 3 * seconds and not hangs
    print(
        f"{'PASS' if ok else 'FAIL'} over {seconds:.1f} s with the menu open: {ticks} ticks "
        f"(one per 250 ms from a background thread), {renders} window renders, "
        f"{len(hangs)} hang reports {hangs}; {' '.join(menu)}"
    )


if __name__ == "__main__":
    main()
