import json
import os
import subprocess
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer

CA_CERT, CA_KEY, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])


class Signer(BaseHTTPRequestHandler):
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        subj = req["subject"]
        name = (subj.get("names") or [{}])[0]
        with tempfile.TemporaryDirectory() as d:
            csr, ext, out = (os.path.join(d, f) for f in ("req.csr", "ext.cnf", "out.crt"))
            with open(csr, "w") as f:
                f.write(req["certificate_request"])
            ca = req.get("profile") == "CA"
            with open(ext, "w") as f:
                if ca:
                    f.write("basicConstraints=critical,CA:TRUE\n")
                    f.write("keyUsage=critical,digitalSignature,keyCertSign,cRLSign\n")
                else:
                    f.write("basicConstraints=critical,CA:FALSE\n")
                    f.write("keyUsage=critical,digitalSignature,keyEncipherment\n")
                    f.write("extendedKeyUsage=serverAuth,clientAuth\n")
                    f.write("subjectAltName=" + ",".join("DNS:" + h for h in req["hosts"]) + "\n")
            subject = [] if ca else ["-subj", f"/O={name['O']}/OU={name['OU']}/CN={subj['CN']}"]
            subprocess.run(
                ["openssl", "x509", "-req", "-in", csr, "-CA", CA_CERT, "-CAkey", CA_KEY, "-CAcreateserial", "-days", "90",
                 *subject, "-extfile", ext, "-out", out],
                check=True, capture_output=True)
            with open(out) as f:
                body = json.dumps({"success": True, "result": {"certificate": f.read()}, "errors": [], "messages": []})
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass


HTTPServer(("0.0.0.0", PORT), Signer).serve_forever()
