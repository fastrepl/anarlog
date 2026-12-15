"""Seeds an installed app's app.db and vault with an interrupted recording: a pending capture
marker, its transcript and one 60 s stereo recovery chunk, as a force quit mid-recording leaves.

  seed.py <app.db> <english_1 audio.wav> <port> <out-dir>
"""

import datetime
import json
import pathlib
import sqlite3
import struct
import sys
import time
import uuid
import wave


def main():
    db, audio, port, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), pathlib.Path(sys.argv[4])
    vault = pathlib.Path(db).parent
    session = str(uuid.uuid4())
    transcript = str(uuid.uuid4())
    started = int(time.time() * 1000) - 120_000
    con = sqlite3.connect(db, timeout=30)
    upsert = (
        "INSERT INTO app_settings (id, value_json) VALUES (?, ?) "
        "ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json"
    )
    settings = {
        "onboarding_needed": False,
        "ai_language": "en",
        "current_stt_provider": "custom",
        "current_stt_model": "nova-3",
        "spoken_languages": json.dumps(["en"]),
        "ai_provider:stt:custom": {"base_url": f"http://127.0.0.1:{port}"},
        "gpui_toast_dismissals": {"dismissed": ["auth-promotion"], "snoozed": {}},
        "github_star_prompt_answered": True,
    }
    for key, value in settings.items():
        con.execute(upsert, (key, json.dumps(value)))
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    con.execute(
        "INSERT INTO sessions (id, title, created_at, started_at, ended_at, folder_path) "
        "VALUES (?, 'Interrupted recording', ?, ?, '', '')",
        (session, now, now),
    )
    con.execute(
        "INSERT INTO transcripts (id, session_id, started_at_ms) VALUES (?, ?, ?)",
        (transcript, session, started),
    )
    marker = {
        "version": 1,
        "sessionId": session,
        "transcriptId": transcript,
        "retainAudio": True,
        "startedAt": started,
        "createdAt": now,
        "ownerUserId": "",
        "memo": "",
        "provider": "custom",
        "model": "nova-3",
    }
    con.execute(upsert, (f"capture_lifecycle_pending:{session}", json.dumps(marker)))
    con.commit()
    con.close()

    chunks = vault / "sessions" / session / "audio-recovery"
    chunks.mkdir(parents=True, exist_ok=True)
    with wave.open(audio) as source:
        rate = source.getframerate()
        frames = source.readframes(rate * 60)
    samples = struct.unpack(f"<{len(frames) // 2}h", frames)
    duration_ms = len(samples) * 1000 // rate
    chunk = chunks / f"{started}-0-{duration_ms}-0.mp3"
    with wave.open(str(chunk), "wb") as target:
        target.setnchannels(2)
        target.setsampwidth(2)
        target.setframerate(rate)
        target.writeframes(b"".join(struct.pack("<hh", 0, sample) for sample in samples))
    (out / "session.txt").write_text(f"{session}\n{chunks}\n", encoding="utf-8")
    print(f"session {session} transcript {transcript} chunk {chunk.name} ({duration_ms} ms)")


if __name__ == "__main__":
    main()
