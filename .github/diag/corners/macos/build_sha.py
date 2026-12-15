"""Checks that an installed app binary carries each given commit prefix (About's SHA).

build_sha.py <binary> <prefix>...      prints where each prefix appears; exit 1 when one is missing
"""

import sys


def main():
    data = open(sys.argv[1], "rb").read()
    missing = []
    for prefix in sys.argv[2:]:
        needle = prefix.encode()
        hits = []
        start = data.find(needle)
        while start != -1 and len(hits) < 3:
            hits.append(ascii(data[start : start + 12]))
            start = data.find(needle, start + 1)
        print(f"{prefix}: {len(hits)} hit(s) {hits}")
        if not hits:
            missing.append(prefix)
    sys.exit(1 if missing or len(sys.argv) < 3 else 0)


if __name__ == "__main__":
    main()
