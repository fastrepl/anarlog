"""SCRATCH (ANAR-106): marks onboarding finished in a --profile library so Settings opens directly.

  seed.py <library.sqlite>
"""

import sqlite3
import sys

con = sqlite3.connect(sys.argv[1], timeout=30)
upsert = (
    "INSERT INTO app_settings (id, value_json) VALUES (?, ?) "
    "ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json"
)
for key, value in [
    ("onboarding_needed", "false"),
    ("ai_language", '"en"'),
    ("theme", '"light"'),
    ("current_stt_provider", '"deepgram"'),
    ("current_stt_model", '"nova-3"'),
    ("current_llm_provider", '"ollama"'),
    ("current_llm_model", '"llama3.2"'),
    ("gpui_toast_dismissals", '{"dismissed":["auth-promotion"],"snoozed":{}}'),
]:
    con.execute(upsert, (key, value))
con.commit()
print(con.execute("SELECT id, value_json FROM app_settings ORDER BY id").fetchall())
con.close()
