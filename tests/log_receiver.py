import gzip
import socket
import sys

proto, port, out = sys.argv[1], int(sys.argv[2]), sys.argv[3]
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
