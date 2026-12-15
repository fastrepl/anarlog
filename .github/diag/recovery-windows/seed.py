"""Prepares an installed or built app's app.db for the repro.

  seed.py settings <app.db> <port>              point transcription at the loopback endpoint
  seed.py pending <app.db> <out-dir>            find the recording a kill left pending
  seed.py interrupted <app.db> <audio.wav> <out-dir>
                                                fallback when the runner can't record: a pending
                                                marker, its transcript and a 60 s stereo chunk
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

UPSERT = (
    "INSERT INTO app_settings (id, value_json) VALUES (?, ?) "
    "ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json"
)


def settings(db, port):
    values = {
        "onboarding_needed": False,
        "ai_language": "en",
        "current_stt_provider": "custom",
        "current_stt_model": "nova-3",
        "spoken_languages": json.dumps(["en"]),
        "ai_provider:stt:custom": {"base_url": f"http://127.0.0.1:{port}"},
        "gpui_toast_dismissals": {"dismissed": ["auth-promotion"], "snoozed": {}},
        "github_star_prompt_answered": True,
    }
    con = sqlite3.connect(db, timeout=30)
    for key, value in values.items():
        con.execute(UPSERT, (key, json.dumps(value)))
    con.commit()
    con.close()
    print(f"settings point transcription at 127.0.0.1:{port}")


def write_session(out, session, vault):
    chunks = vault / "sessions" / session / "audio-recovery"
    (out / "session.txt").write_text(f"{session}\n{chunks}\n", encoding="utf-8")
    return chunks


def pending(db, out):
    con = sqlite3.connect(db, timeout=30)
    rows = con.execute(
        "SELECT id, value_json FROM app_settings WHERE id GLOB 'capture_lifecycle_pending:*'"
    ).fetchall()
    con.close()
    if not rows:
        print("no pending capture marker")
        return 1
    session = rows[0][0].split(":", 1)[1]
    chunks = write_session(out, session, pathlib.Path(db).parent)
    files = sorted(path.name for path in chunks.glob("*")) if chunks.exists() else []
    print(f"pending session {session}: {rows[0][1]}")
    print(f"audio-recovery: {files}")
    return 0


def interrupted(db, audio, out):
    vault = pathlib.Path(db).parent
    session = str(uuid.uuid4())
    transcript = str(uuid.uuid4())
    started = int(time.time() * 1000) - 120_000
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    con = sqlite3.connect(db, timeout=30)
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
    con.execute(UPSERT, (f"capture_lifecycle_pending:{session}", json.dumps(marker)))
    con.commit()
    con.close()

    chunks = write_session(out, session, vault)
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
    print(f"seeded session {session} transcript {transcript} chunk {chunk.name} ({duration_ms} ms)")
    return 0


def main():
    command, db = sys.argv[1], sys.argv[2]
    if command == "settings":
        settings(db, int(sys.argv[3]))
        return 0
    if command == "pending":
        return pending(db, pathlib.Path(sys.argv[3]))
    if command == "interrupted":
        return interrupted(db, sys.argv[3], pathlib.Path(sys.argv[4]))
    raise SystemExit(f"unknown command {command}")


if __name__ == "__main__":
    sys.exit(main())
