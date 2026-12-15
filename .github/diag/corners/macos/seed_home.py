"""Marks onboarding finished and loads the screens fixtures into an installed app's app.db.

  seed_home.py <app.db> <tests/screens dir>
"""

import pathlib
import sqlite3
import sys


def main():
    db, fixtures = sys.argv[1], pathlib.Path(sys.argv[2])
    con = sqlite3.connect(db, timeout=30)
    upsert = (
        "INSERT INTO app_settings (id, value_json) VALUES (?, ?) "
        "ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json"
    )
    con.execute(upsert, ("onboarding_needed", "false"))
    con.execute(upsert, ("ai_language", '"en"'))
    # A returning user's notices: a BYOK transcription provider is set and the sign-in promotion
    # and GitHub star prompts were answered, so no setup toast or card covers Home.
    con.execute(upsert, ("current_stt_provider", '"deepgram"'))
    con.execute(upsert, ("current_stt_model", '"nova-3"'))
    con.execute(upsert, ("gpui_toast_dismissals", '{"dismissed":["auth-promotion"],"snoozed":{}}'))
    con.execute(upsert, ("github_star_prompt_answered", "true"))
    con.commit()
    failed = []
    for path in sorted(fixtures.glob("*.sql")):
        try:
            con.executescript(path.read_text(encoding="utf-8"))
            print(f"applied {path.name}")
        except sqlite3.Error as error:
            failed.append(path.name)
            print(f"FAILED {path.name}: {error}")
    con.commit()
    for table in ("sessions", "folders", "events", "templates"):
        try:
            count = con.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
            print(f"{table}: {count}")
        except sqlite3.Error as error:
            print(f"{table}: {error}")
    con.close()
    if "00-library.sql" in failed or "80-templates-folders.sql" in failed:
        sys.exit("the Home fixtures did not apply")


if __name__ == "__main__":
    main()
