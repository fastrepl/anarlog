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
import os
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
# Channel 0 is the microphone and channel 1 is system audio in the app's live session. Each
# channel walks its own script, one sentence per few seconds of speech it receives.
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
# int16 RMS of about -40 dBFS: silence from a null sink stays far below it, speech far above.
SPEECH_RMS = 330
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

state_lock = threading.Lock()
state = {"listen_sessions": [], "batch_requests": [], "chat_requests": []}
state_path = None


def save_state():
    with state_lock:
        text = json.dumps(state, indent=2)
    with open(state_path + ".tmp", "w") as file:
        file.write(text)
    os.replace(state_path + ".tmp", state_path)


def results(channel, start, duration, sentence, channels):
    words = sentence.rstrip(".").split()
    step = duration / len(words)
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
                    "words": [
                        {
                            "word": word.lower(),
                            "punctuated_word": word
                            + ("." if index == len(words) - 1 else ""),
                            "start": start + index * step,
                            "end": start + (index + 1) * step,
                            "confidence": 0.99,
                            "speaker": 0,
                            "language": "en",
                        }
                        for index, word in enumerate(words)
                    ],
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


def decode(audio):
    """The sample rate and the int16 samples of each channel of any audio file ffmpeg reads."""
    decoded = subprocess.run(
        [
            "ffmpeg",
            "-nostdin",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-f",
            "wav",
            "-c:a",
            "pcm_s16le",
            "-ar",
            "16000",
            "pipe:1",
        ],
        input=audio,
        capture_output=True,
        check=False,
    )
    if decoded.returncode != 0:
        raise ValueError(
            "ffmpeg could not decode the audio: "
            + decoded.stderr.decode(errors="replace").strip()
        )
    data = decoded.stdout
    offset = 12
    layout = None
    pcm = None
    while offset + 8 <= len(data):
        kind = data[offset : offset + 4]
        size = struct.unpack("<I", data[offset + 4 : offset + 8])[0]
        chunk = data[offset + 8 : offset + 8 + size]
        if kind == b"fmt ":
            layout = struct.unpack("<HHIIHH", chunk[:16])[:4]
        elif kind == b"data":
            pcm = chunk
        offset += 8 + size + (size & 1)
    if layout is None or pcm is None:
        raise ValueError("ffmpeg's WAV output has no fmt or data chunk")
    _, channels, rate, _ = layout
    values = array.array("h")
    values.frombytes(pcm[: len(pcm) - len(pcm) % 2])
    if sys.byteorder == "big":
        values.byteswap()
    return rate, [values[channel::channels] for channel in range(channels)]


def speech_ends(samples, rate):
    """The times at which a channel has accumulated each sentence's worth of speech."""
    window = rate // 10
    speech = 0.0
    ends = []
    for start in range(0, len(samples) - window + 1, window):
        chunk = samples[start : start + window]
        if math.sqrt(sum(sample * sample for sample in chunk) / window) >= SPEECH_RMS:
            speech += window / rate
            if speech >= SECONDS_PER_SENTENCE * (len(ends) + 1):
                ends.append((start + window) / rate)
    return speech, ends


def batch_words(sentence, start, duration, channel):
    words = sentence.rstrip(".").split()
    step = duration / len(words)
    return [
        {
            "word": word.lower(),
            "punctuated_word": word + ("." if index == len(words) - 1 else ""),
            "start": start + index * step,
            "end": start + (index + 1) * step,
            "confidence": 0.99,
            "speaker": channel,
        }
        for index, word in enumerate(words)
    ]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):
        sys.stderr.write("fake_providers: " + (format % args) + "\n")

    def do_GET(self):
        path = urllib.parse.urlsplit(self.path).path.rstrip("/")
        if self.headers.get("Upgrade", "").lower() == "websocket" and path.endswith(
            "/listen"
        ):
            self.listen()
            return
        self.send_error(404)

    def do_POST(self):
        path = urllib.parse.urlsplit(self.path).path.rstrip("/")
        body = self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        if path.endswith("/listen"):
            self.transcribe(body)
            return
        if not path.endswith("/chat/completions"):
            self.send_error(404)
            return
        request = json.loads(body or b"{}")
        with state_lock:
            state["chat_requests"].append({"path": self.path, "body": request})
        save_state()
        if request.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            for line in SUMMARY.splitlines(keepends=True):
                chunk = {"choices": [{"index": 0, "delta": {"content": line}}]}
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            done = {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}
            self.wfile.write(b"data: " + json.dumps(done).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")
            self.close_connection = True
            return
        self.send_json_response(
            {
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": SUMMARY},
                        "finish_reason": "stop",
                    }
                ]
            }
        )

    def send_json_response(self, value):
        reply = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)

    def transcribe(self, body):
        record = {
            "query": dict(
                urllib.parse.parse_qsl(urllib.parse.urlsplit(self.path).query)
            ),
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
        results = []
        for channel, samples in enumerate(channels):
            speech, ends = speech_ends(samples, rate)
            script = CHANNEL_SCRIPTS.get(channel, [])
            sentences = [
                (script[index % len(script)], end)
                for index, end in enumerate(ends)
                if script
            ]
            words = [
                word
                for sentence, end in sentences
                for word in batch_words(sentence, max(end - 2.0, 0.0), 2.0, channel)
            ]
            record["channels"].append(
                {
                    "seconds": len(samples) / rate,
                    "speech_seconds": speech,
                    "sentences": len(sentences),
                }
            )
            results.append(
                {
                    "alternatives": [
                        {
                            "transcript": " ".join(
                                sentence for sentence, _ in sentences
                            ),
                            "confidence": 0.99,
                            "words": words,
                        }
                    ]
                }
            )
        save_state()
        duration = max((len(samples) / rate for samples in channels), default=0.0)
        self.send_json_response(
            {
                "metadata": {
                    "request_id": "e2e",
                    "created": "1970-01-01T00:00:00Z",
                    "duration": duration,
                    "channels": len(channels),
                },
                "results": {"channels": results},
            }
        )

    def listen(self):
        query = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(self.path).query))
        channels = int(query.get("channels", "1"))
        rate = int(query.get("sample_rate", "16000"))
        key = self.headers["Sec-WebSocket-Key"]
        accept = base64.b64encode(
            hashlib.sha1((key + WS_GUID).encode()).digest()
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

        frame_bytes = 2 * channels
        window = rate // 10
        pending = b""
        sums = [0.0] * channels
        counted = 0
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
                    message = json.loads(payload or b"{}")
                    with state_lock:
                        session["controls"].append(message.get("type"))
                    if message.get("type") == "CloseStream":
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
                usable = len(pending) - len(pending) % frame_bytes
                samples = struct.unpack(f"<{usable // 2}h", pending[:usable])
                pending = pending[usable:]
                for offset in range(0, len(samples), channels):
                    for channel in range(channels):
                        sample = samples[offset + channel]
                        sums[channel] += sample * sample
                    counted += 1
                    if counted < window:
                        continue
                    seconds = counted / rate
                    for channel in range(channels):
                        rms = math.sqrt(sums[channel] / counted)
                        stats = session["channels"][channel]
                        with state_lock:
                            stats["seconds"] += seconds
                            stats["peak_rms"] = max(stats["peak_rms"], round(rms, 1))
                            if rms >= SPEECH_RMS:
                                stats["speech_seconds"] += seconds
                        due = int(stats["speech_seconds"] // SECONDS_PER_SENTENCE)
                        script = CHANNEL_SCRIPTS.get(channel)
                        if script and due > stats["sentences"]:
                            sentence = script[stats["sentences"] % len(script)]
                            with state_lock:
                                stats["sentences"] = due
                            self.send_json(
                                results(
                                    channel,
                                    max(clock - 2.0, 0.0),
                                    2.0,
                                    sentence,
                                    channels,
                                )
                            )
                    clock += seconds
                    sums = [0.0] * channels
                    counted = 0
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
        data = b""
        while len(data) < size:
            chunk = self.rfile.read(size - len(data))
            if not chunk:
                raise ConnectionError("client closed the socket")
            data += chunk
        return data

    def read_frame(self):
        first, second = self.read_exact(2)
        opcode = first & 0x0F
        length = second & 0x7F
        if length == 126:
            length = struct.unpack(">H", self.read_exact(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", self.read_exact(8))[0]
        mask = self.read_exact(4) if second & 0x80 else b"\0\0\0\0"
        payload = bytearray(self.read_exact(length))
        for index in range(length):
            payload[index] ^= mask[index % 4]
        return opcode, bytes(payload)

    def send_frame(self, opcode, payload):
        header = bytes([0x80 | opcode])
        if len(payload) < 126:
            header += bytes([len(payload)])
        elif len(payload) < 1 << 16:
            header += bytes([126]) + struct.pack(">H", len(payload))
        else:
            header += bytes([127]) + struct.pack(">Q", len(payload))
        self.wfile.write(header + payload)
        self.wfile.flush()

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
    server.daemon_threads = True
    print(
        f"fake_providers: listening on 127.0.0.1:{args.port}",
        file=sys.stderr,
        flush=True,
    )
    server.serve_forever()


if __name__ == "__main__":
    main()
