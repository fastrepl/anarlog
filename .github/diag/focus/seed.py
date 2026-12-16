import json
import pathlib
import sqlite3
import sys

profile = pathlib.Path(sys.argv[1])
settings = {
    "telemetry_consent": False,
    "crash_reporting_consent": False,
    "onboarding_needed": False,
    "ai_language": "en",
    "current_stt_provider": "custom",
    "current_stt_model": "nova-3",
    "spoken_languages": json.dumps(["en"]),
    "ai_provider:stt:custom": {"base_url": "http://127.0.0.1:18089"},
    "gpui_toast_dismissals": {"dismissed": ["auth-promotion"], "snoozed": {}},
    "github_star_prompt_answered": True,
    "floating_bar_enabled": True,
}
with sqlite3.connect(profile / "app.db", timeout=30) as db:
    db.executemany(
        "INSERT INTO app_settings (id, value_json) VALUES (?, ?) "
        "ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
        [(name, json.dumps(value)) for name, value in settings.items()],
    )
(profile / "zoom.json").write_text("1.25")
