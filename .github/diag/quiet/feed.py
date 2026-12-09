"""HTTPS update feed for the quiet-update diag: serves feed.json for any /feed/* path and the
files under --files at /files/<name>, logging every request with a timestamp."""
import argparse
import datetime
import http.server
import os
import ssl
import sys

parser = argparse.ArgumentParser()
parser.add_argument("--port", type=int, default=8443)
parser.add_argument("--cert", required=True)
parser.add_argument("--key", required=True)
parser.add_argument("--manifest", required=True)
parser.add_argument("--files", required=True)
parser.add_argument("--log", required=True)
args = parser.parse_args()


def log(message):
    line = f"{datetime.datetime.now().strftime('%H:%M:%S.%f')[:-3]} {message}"
    with open(args.log, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")
    print(line, flush=True)


class Handler(http.server.BaseHTTPRequestHandler):
    def send_bytes(self, body, content_type):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        agent = self.headers.get("User-Agent", "")
        if self.path.startswith("/feed"):
            with open(args.manifest, "rb") as handle:
                body = handle.read()
            log(f"feed GET {self.path} ua={agent!r} -> 200 ({len(body)} bytes)")
            self.send_bytes(body, "application/json")
            return
        if self.path.startswith("/files/"):
            path = os.path.join(args.files, os.path.basename(self.path))
            if os.path.isfile(path):
                with open(path, "rb") as handle:
                    body = handle.read()
                log(f"file GET {self.path} ua={agent!r} -> 200 ({len(body)} bytes)")
                self.send_bytes(body, "application/octet-stream")
                return
        log(f"GET {self.path} ua={agent!r} -> 404")
        self.send_error(404)

    def log_message(self, *_):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(args.cert, args.key)
server.socket = context.wrap_socket(server.socket, server_side=True)
log(f"serving https://127.0.0.1:{args.port}")
sys.stdout.flush()
server.serve_forever()
