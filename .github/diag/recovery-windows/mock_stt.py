"""Loopback transcription for the repro: the live WebSocket from the Linux journey's fake
providers, so recordings start and stream, plus a prerecorded endpoint that either answers with
unlabeled words (so on-device diarization runs) or never answers.

  mock_stt.py <fake_providers dir> <port> <log> <mode: words|stall>
"""

import json
import sys
import time
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, sys.argv[1])
import fake_providers  # noqa: E402

PORT, LOG, MODE = int(sys.argv[2]), sys.argv[3], sys.argv[4]


def note(line):
    with open(LOG, "a", encoding="utf-8") as log:
        log.write(f"{time.strftime('%H:%M:%S')} {line}\n")


def words(channel):
    if channel == 0:
        return []
    return [
        {"word": f"word{index}", "start": index * 0.5, "end": index * 0.5 + 0.4, "confidence": 1.0}
        for index in range(110)
    ]


class Handler(fake_providers.Handler):
    def do_GET(self):
        note(f"GET {self.path}")
        super().do_GET()

    def do_POST(self):
        if not self.path.split("?")[0].rstrip("/").endswith("/listen"):
            super().do_POST()
            return
        length = int(self.headers.get("content-length") or 0)
        self.rfile.read(length)
        note(f"POST {self.path} {length} bytes ({MODE})")
        if MODE == "stall" or not Path(LOG + ".relaunched").exists():
            time.sleep(3600)
            return
        body = json.dumps(
            {
                "metadata": {"request_id": "diag"},
                "results": {
                    "channels": [
                        {
                            "alternatives": [
                                {
                                    "transcript": " ".join(word["word"] for word in words(channel)),
                                    "confidence": 1.0,
                                    "words": words(channel),
                                }
                            ]
                        }
                        for channel in range(2)
                    ]
                },
            }
        ).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        note("answered")


fake_providers.state_path = LOG + ".state.json"
fake_providers.save_state()
server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
server.daemon_threads = True
server.serve_forever()
