"""Prints where each given commit prefix appears in an installed app binary (About's SHA).

  build_sha.py <binary> <prefix>...
"""

import sys


def main():
    data = open(sys.argv[1], "rb").read()
    for prefix in sys.argv[2:]:
        needle = prefix.encode()
        hits = []
        start = data.find(needle)
        while start != -1 and len(hits) < 3:
            hits.append(data[start : start + 12].decode("ascii", "replace"))
            start = data.find(needle, start + 1)
        print(f"{prefix}: {len(hits)} hit(s) {hits}")


if __name__ == "__main__":
    main()
