"""A Deepgram-compatible batch endpoint on loopback for the repro.

  mock_stt.py <port> <log> <mode>   mode: words (answers with unlabeled words) | stall (never answers)
"""

import http.server
import json
import sys
import time


PORT, LOG, MODE = int(sys.argv[1]), sys.argv[2], sys.argv[3]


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


class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        self.rfile.read(length)
        note(f"POST {self.path} {length} bytes ({MODE})")
        if MODE == "stall":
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

    def do_GET(self):
        note(f"GET {self.path}")
        self.send_response(404)
        self.end_headers()

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
