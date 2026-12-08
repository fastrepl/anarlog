# /// script
# requires-python = ">=3.10"
# dependencies = ["numpy==2.3.5", "pyroomacoustics==0.10.1"]
# ///
"""Room impulse responses for the echo-cancellation matrix in
`src/native_meeting/echo/tests/matrix.rs`.

    uv run crates/audio-actual/data/echo_matrix/generate_rirs.py

Each room is a pyroomacoustics shoebox (image source method, no ray tracing, so
the output is deterministic) with a loudspeaker and a microphone at a laptop,
desk or room distance. The responses are trimmed of the simulator's fractional
delay padding, cut where their energy has decayed by 60 dB, peak-normalized and
written as 48 kHz (the meeting helper's rate) mono 16-bit WAVs. The test sets
the echo level itself, so only the shape of each response matters.
"""

from __future__ import annotations

import wave
from pathlib import Path

import numpy as np
import pyroomacoustics as pra

SAMPLE_RATE = 48_000
OUT = Path(__file__).parent / "rirs"

# name: (room size m, RT60 s, loudspeaker position m, microphone offset from it m)
ROOMS = {
    "laptop_office": ((4.0, 3.5, 2.7), 0.3, (2.0, 1.6, 0.9), (0.0, 0.15, 0.05)),
    "meeting_room": ((6.0, 5.0, 3.0), 0.5, (2.5, 2.0, 1.0), (0.4, 0.3, 0.1)),
    "reverberant_hall": ((10.0, 8.0, 4.0), 0.8, (4.0, 3.0, 1.2), (0.8, 0.6, 0.0)),
}


def rir(size, rt60, speaker, offset) -> np.ndarray:
    absorption, max_order = pra.inverse_sabine(rt60, size)
    room = pra.ShoeBox(
        size,
        fs=SAMPLE_RATE,
        materials=pra.Material(absorption),
        max_order=max_order,
        use_rand_ism=False,
        air_absorption=False,
    )
    room.add_source(list(speaker))
    room.add_microphone(np.add(speaker, offset))
    room.compute_rir()
    response = np.asarray(room.rir[0][0], dtype=np.float64)
    response = response[pra.constants.get("frac_delay_length") // 2 :]
    energy = np.cumsum(response[::-1] ** 2)[::-1]
    end = int(np.argmax(energy < energy[0] * 1e-6)) or len(response)
    response = response[:end]
    return response / np.max(np.abs(response))


def write(path: Path, samples: np.ndarray) -> None:
    pcm = np.round(samples * 32_767).astype("<i2")
    with wave.open(str(path), "wb") as out:
        out.setnchannels(1)
        out.setsampwidth(2)
        out.setframerate(SAMPLE_RATE)
        out.writeframes(pcm.tobytes())


def main() -> None:
    OUT.mkdir(exist_ok=True)
    for name, (size, rt60, speaker, offset) in ROOMS.items():
        response = rir(size, rt60, speaker, offset)
        write(OUT / f"{name}.wav", response)
        print(f"{name}: {len(response) / SAMPLE_RATE:.3f} s")


if __name__ == "__main__":
    main()
