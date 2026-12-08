import gzip
import socket
import sys

proto, port, out = sys.argv[1], int(sys.argv[2]), sys.argv[3]

if proto == "http":
    import json
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class Recorder(BaseHTTPRequestHandler):
        def handle_one(self):
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            if self.headers.get("Content-Encoding") == "gzip":
                body = gzip.decompress(body)
            record = {"method": self.command, "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body.decode(errors="replace")}
            with open(out, "a") as f:
                f.write(json.dumps(record) + "\n")
            status, reply = (400, b'{"error":"invalid_grant","error_description":"mock rejects"}') if self.path == "/token" else (200, b"{}")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

        do_GET = do_POST = do_PUT = do_OPTIONS = handle_one

        def log_message(self, *args):
            pass

    ThreadingHTTPServer(("127.0.0.1", port), Recorder).serve_forever()
kind = socket.SOCK_DGRAM if proto == "udp" else socket.SOCK_STREAM
s = socket.socket(socket.AF_INET, kind)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port))
s.settimeout(30)
with open(out, "wb", buffering=0) as f:
    if proto == "udp":
        while True:
            try:
                data, _ = s.recvfrom(65535)
            except socket.timeout:
                break
            f.write(gzip.decompress(data) if data[:2] == b"\x1f\x8b" else data)
            f.write(b"\n")
    else:
        s.listen(1)
        try:
            conn, _ = s.accept()
            while True:
                data = conn.recv(65535)
                if not data:
                    break
                f.write(data)
        except socket.timeout:
            pass
