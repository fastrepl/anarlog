"""Deterministic stand-ins for the transcription and language-model providers.

One HTTP server on 127.0.0.1 answers both, so the app only ever talks to this machine:

- A Deepgram-compatible live transcription WebSocket (GET /v1/listen), which is what the app's
  "Custom" transcription provider speaks. It measures the level of every channel it receives
  and, for every few seconds of speech-level audio on a channel, answers with that channel's next
  fixed sentence. The transcript therefore proves the fixture audio reached the provider through
  the app's own capture, while staying the same on every run.
- Deepgram's prerecorded transcription (POST /v1/listen), which the app calls with the recording
  (an MP3) after it stops. It decodes the file with ffmpeg and applies the same rule to each
  of the file's channels.
- An OpenAI-compatible /chat/completions endpoint, which is what the app's "Custom" language
  model provider speaks. It streams a fixed Markdown summary.

Every request and the per-channel levels are written to the state file as JSON, so the journey
can say what reached the provider when it fails.

  fake_providers.py --port 8765 --state state.json
"""

import argparse
import array
import base64
import hashlib
import json
import math
import operator
import os
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

try:
    from math import sumprod  # Python 3.12+: sum of products in C
except ImportError:

    def sumprod(a, b):
        return sum(map(operator.mul, a, b))


# ---------------------------------------------------------------- data

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
CHANNEL_SCRIPTS = {
    0: [
        "The microphone fixture opens the meeting with the release plan.",
        "The microphone fixture asks who owns the Linux recording lane.",
        "The microphone fixture agrees to review the nightly results.",
    ],
    1: [
        "The system audio fixture answers that the lane runs every night.",
        "The system audio fixture says failures upload the accessibility tree.",
        "The system audio fixture promises to keep the fixtures deterministic.",
    ],
}
SPEECH_RMS = 330
SPEECH_POWER = SPEECH_RMS * SPEECH_RMS
SECONDS_PER_SENTENCE = 3.0
SUMMARY = "\n".join(
    [
        "# Fixture meeting",
        "",
        "## Key points",
        "",
        "- The microphone fixture spoke during the recording.",
        "- The system audio fixture spoke during the recording.",
        "",
        "## Action items",
        "",
        "- Keep the Linux recording journey green.",
    ]
)


def sse(value):
    return b"data: " + json.dumps(value).encode() + b"\n\n"


# The chat replies never change, so they are encoded once.
SSE_BODY = b"".join(
    [sse({"choices": [{"index": 0, "delta": {"content": line}}]}) for line in SUMMARY.splitlines(keepends=True)]
    + [
        sse({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        b"data: [DONE]\n\n",
    ]
)
JSON_BODY = json.dumps(
    {
        "choices": [
            {
                "index": 0,
                "message": {"role": "assistant", "content": SUMMARY},
                "finish_reason": "stop",
            }
        ]
    }
).encode()

# ---------------------------------------------------------------- state

state_lock = threading.Lock()
state = {"listen_sessions": [], "batch_requests": [], "chat_requests": []}
state_path = None


def save_state():
    # Serialise and replace under one lock so concurrent saves never share the temp file.
    with state_lock:
        tmp = state_path + ".tmp"
        with open(tmp, "w") as file:
            json.dump(state, file, indent=2)
        os.replace(tmp, state_path)


# ---------------------------------------------------------------- audio and transcripts


def word_items(sentence, start, duration, speaker, **extra):
    words = sentence.rstrip(".").split()
    step = duration / len(words)
    last = len(words) - 1
    return [
        {
            "word": word.lower(),
            "punctuated_word": word + ("." if index == last else ""),
            "start": start + index * step,
            "end": start + (index + 1) * step,
            "confidence": 0.99,
            "speaker": speaker,
            **extra,
        }
        for index, word in enumerate(words)
    ]


def live_result(channel, start, duration, sentence, channels):
    return {
        "type": "Results",
        "start": start,
        "duration": duration,
        "is_final": True,
        "speech_final": True,
        "from_finalize": False,
        "channel": {
            "alternatives": [
                {
                    "transcript": sentence,
                    "confidence": 0.99,
                    "languages": ["en"],
                    "words": word_items(sentence, start, duration, 0, language="en"),
                }
            ]
        },
        "metadata": {
            "request_id": "e2e",
            "model_info": {"name": "e2e", "version": "1", "arch": "fake"},
            "model_uuid": "e2e",
        },
        "channel_index": [channel, channels],
    }


def pcm16(raw):
    """Little-endian int16 bytes as an array of native samples."""
    values = array.array("h")
    values.frombytes(raw[: len(raw) & ~1])
    if sys.byteorder == "big":
        values.byteswap()
    return values


def decode(audio):
    """The sample rate and the int16 samples of each channel of any audio file ffmpeg reads."""
    decoded = subprocess.run(
        ["ffmpeg", "-nostdin", "-loglevel", "error", "-i", "pipe:0",
         "-f", "wav", "-c:a", "pcm_s16le", "-ar", "16000", "pipe:1"],
        input=audio,
        capture_output=True,
        check=False,
    )
    if decoded.returncode != 0:
        raise ValueError(
            "ffmpeg could not decode the audio: " + decoded.stderr.decode(errors="replace").strip()
        )
    data = decoded.stdout
    offset = 12
    layout = pcm = None
    while offset + 8 <= len(data):
        kind = data[offset : offset + 4]
        size = struct.unpack_from("<I", data, offset + 4)[0]
        chunk = data[offset + 8 : offset + 8 + size]
        if kind == b"fmt ":
            layout = struct.unpack("<HHII", chunk[:12])
        elif kind == b"data":
            pcm = chunk
        offset += 8 + size + (size & 1)
    if layout is None or pcm is None:
        raise ValueError("ffmpeg's WAV output has no fmt or data chunk")
    _, channels, rate, _ = layout
    values = pcm16(pcm)
    return rate, [values[channel::channels] for channel in range(channels)]


def speech_ends(samples, rate):
    """The times at which a channel has accumulated each sentence's worth of speech."""
    window = rate // 10
    threshold = SPEECH_POWER * window
    seconds = window / rate
    speech = 0.0
    ends = []
    for start in range(0, len(samples) - window + 1, window):
        chunk = samples[start : start + window]
        if sumprod(chunk, chunk) >= threshold:
            speech += seconds
            if speech >= SECONDS_PER_SENTENCE * (len(ends) + 1):
                ends.append((start + window) / rate)
    return speech, ends


# ---------------------------------------------------------------- server


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True  # small WebSocket frames must not wait for ACKs

    def log_message(self, format, *args):
        sys.stderr.write("fake_providers: " + (format % args) + "\n")

    def route(self):
        url = urllib.parse.urlsplit(self.path)
        return url.path.rstrip("/"), dict(urllib.parse.parse_qsl(url.query))

    def do_GET(self):
        path, query = self.route()
        if self.headers.get("Upgrade", "").lower() == "websocket" and path.endswith("/listen"):
            self.listen(query)
        else:
            self.send_error(404)

    def do_POST(self):
        path, query = self.route()
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if path.endswith("/listen"):
            self.transcribe(body, query)
        elif path.endswith("/chat/completions"):
            self.chat(body)
        else:
            self.send_error(404)

    def send_body(self, content_type, body):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def chat(self, body):
        request = json.loads(body or b"{}")
        with state_lock:
            state["chat_requests"].append({"path": self.path, "body": request})
        save_state()
        if not request.get("stream"):
            self.send_body("application/json", JSON_BODY)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(SSE_BODY)
        self.close_connection = True

    def transcribe(self, body, query):
        record = {
            "query": query,
            "content_type": self.headers.get("Content-Type"),
            "bytes": len(body),
            "channels": [],
        }
        with state_lock:
            state["batch_requests"].append(record)
        try:
            rate, channels = decode(body)
        except ValueError as error:
            record["error"] = str(error)
            save_state()
            self.send_error(415, str(error))
            return
        channel_results = []
        for channel, samples in enumerate(channels):
            speech, ends = speech_ends(samples, rate)
            script = CHANNEL_SCRIPTS.get(channel)
            sentences = [(script[i % len(script)], end) for i, end in enumerate(ends)] if script else []
            record["channels"].append(
                {"seconds": len(samples) / rate, "speech_seconds": speech, "sentences": len(sentences)}
            )
            channel_results.append(
                {
                    "alternatives": [
                        {
                            "transcript": " ".join(sentence for sentence, _ in sentences),
                            "confidence": 0.99,
                            "words": [
                                word
                                for sentence, end in sentences
                                for word in word_items(sentence, max(end - 2.0, 0.0), 2.0, channel)
                            ],
                        }
                    ]
                }
            )
        save_state()
        self.send_body(
            "application/json",
            json.dumps(
                {
                    "metadata": {
                        "request_id": "e2e",
                        "created": "1970-01-01T00:00:00Z",
                        "duration": max((len(s) / rate for s in channels), default=0.0),
                        "channels": len(channels),
                    },
                    "results": {"channels": channel_results},
                }
            ).encode(),
        )

    def listen(self, query):
        channels = int(query.get("channels", "1"))
        rate = int(query.get("sample_rate", "16000"))
        accept = base64.b64encode(
            hashlib.sha1((self.headers["Sec-WebSocket-Key"] + WS_GUID).encode()).digest()
        ).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True

        session = {
            "query": query,
            "channels": [
                {"seconds": 0.0, "speech_seconds": 0.0, "peak_rms": 0.0, "sentences": 0}
                for _ in range(channels)
            ],
            "controls": [],
            "closed": False,
        }
        with state_lock:
            state["listen_sessions"].append(session)
        save_state()

        window = max(rate // 10, 1)  # frames per 100 ms measurement window
        seconds = window / rate
        block = window * channels * 2  # bytes per window
        pending = bytearray()
        clock = 0.0
        last_save = time.monotonic()
        try:
            while True:
                opcode, payload = self.read_frame()
                if opcode == 8:
                    break
                if opcode == 9:
                    self.send_frame(10, payload)
                    continue
                if opcode == 1:
                    kind = json.loads(payload or b"{}").get("type")
                    with state_lock:
                        session["controls"].append(kind)
                    if kind == "CloseStream":
                        self.send_json(
                            {
                                "type": "Metadata",
                                "request_id": "e2e",
                                "created": "1970-01-01T00:00:00Z",
                                "duration": clock,
                                "channels": channels,
                            }
                        )
                        break
                    continue
                if opcode != 2:
                    continue
                pending += payload
                while len(pending) >= block:
                    samples = pcm16(pending[:block])
                    del pending[:block]
                    replies = []
                    with state_lock:
                        for channel, stats in enumerate(session["channels"]):
                            own = samples[channel::channels]
                            rms = math.sqrt(sumprod(own, own) / window)
                            stats["seconds"] += seconds
                            stats["peak_rms"] = max(stats["peak_rms"], round(rms, 1))
                            if rms >= SPEECH_RMS:
                                stats["speech_seconds"] += seconds
                            due = int(stats["speech_seconds"] // SECONDS_PER_SENTENCE)
                            script = CHANNEL_SCRIPTS.get(channel)
                            if script and due > stats["sentences"]:
                                sentence = script[stats["sentences"] % len(script)]
                                stats["sentences"] = due
                                replies.append(
                                    live_result(channel, max(clock - 2.0, 0.0), 2.0, sentence, channels)
                                )
                    clock += seconds
                    for reply in replies:
                        self.send_json(reply)
                if time.monotonic() - last_save > 1:
                    save_state()
                    last_save = time.monotonic()
        except (ConnectionError, OSError):
            pass
        finally:
            with state_lock:
                session["closed"] = True
            save_state()

    def read_exact(self, size):
        data = self.rfile.read(size)  # buffered reader: blocks until size bytes or EOF
        if len(data) < size:
            raise ConnectionError("client closed the socket")
        return data

    def read_frame(self):
        first, second = self.read_exact(2)
        length = second & 0x7F
        if length == 126:
            length = struct.unpack(">H", self.read_exact(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", self.read_exact(8))[0]
        mask = self.read_exact(4) if second & 0x80 else None
        payload = self.read_exact(length)
        if mask and length:
            # Unmask with one big-integer XOR instead of a Python loop per byte.
            key = (mask * (length // 4 + 1))[:length]
            payload = (int.from_bytes(payload, "little") ^ int.from_bytes(key, "little")).to_bytes(
                length, "little"
            )
        return first & 0x0F, payload

    def send_frame(self, opcode, payload):
        size = len(payload)
        if size < 126:
            header = struct.pack(">BB", 0x80 | opcode, size)
        elif size < 1 << 16:
            header = struct.pack(">BBH", 0x80 | opcode, 126, size)
        else:
            header = struct.pack(">BBQ", 0x80 | opcode, 127, size)
        self.wfile.write(header + payload)

    def send_json(self, message):
        self.send_frame(1, json.dumps(message).encode())


def main():
    global state_path
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--state", required=True)
    args = parser.parse_args()
    state_path = args.state
    save_state()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"fake_providers: listening on 127.0.0.1:{args.port}", file=sys.stderr, flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()