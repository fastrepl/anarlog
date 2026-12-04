"""Peak and RMS of a 16-bit PCM WAV; tolerates a header that a stopped recorder never finalized."""

import array
import math
import struct
import sys


def pcm(path):
    data = open(path, "rb").read()
    if data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise SystemExit(f"{path}: not a WAV file ({len(data)} bytes)")
    position, rate, channels, bits = 12, None, None, None
    while position + 8 <= len(data):
        chunk, size = data[position : position + 4], struct.unpack("<I", data[position + 4 : position + 8])[0]
        body = position + 8
        if chunk == b"fmt ":
            _, channels, rate, _, _, bits = struct.unpack("<HHIIHH", data[body : body + 16])
        elif chunk == b"data":
            unfinished = size in (0, 0xFFFFFFFF) or body + size > len(data)
            return rate, channels, bits, data[body : len(data) if unfinished else body + size]
        position = body + size + (size & 1)
    raise SystemExit(f"{path}: no data chunk")


rate, channels, bits, raw = pcm(sys.argv[1])
if bits != 16:
    raise SystemExit(f"{sys.argv[1]}: {bits}-bit samples are not supported")
samples = array.array("h")
samples.frombytes(raw[: len(raw) // 2 * 2])
count = len(samples)
peak = max(map(abs, samples), default=0) / 32768
rms = math.sqrt(sum(sample * sample for sample in samples) / count) / 32768 if count else 0.0


def dbfs(value):
    return f"{20 * math.log10(value):.1f}" if value > 0 else "-inf"


print(
    f"seconds={count / channels / rate:.2f} rate={rate} channels={channels} "
    f"peak={peak:.4f} peak_dbfs={dbfs(peak)} rms={rms:.5f} rms_dbfs={dbfs(rms)}"
)
