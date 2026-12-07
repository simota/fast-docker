import json
import os
import socketserver
import sys
from http.server import BaseHTTPRequestHandler

ROOT = os.environ.get("VOL_ROOT", "/data/volumes")
SOCK = sys.argv[1]
mounts = {}


class H(BaseHTTPRequestHandler):
    def address_string(self):
        return "plugin"

    def log_message(self, *a):
        pass

    def reply(self, obj):
        data = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/vnd.docker.plugins.v1.2+json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        req = json.loads(self.rfile.read(n) or b"{}")
        name = req.get("Name", "")
        path = os.path.join(ROOT, name)
        op = self.path.strip("/")
        if op == "Plugin.Activate":
            return self.reply({"Implements": ["VolumeDriver"]})
        if op == "VolumeDriver.Create":
            os.makedirs(path, exist_ok=True)
            opts = req.get("Opts") or {}
            if opts.get("tmpfs"):
                if os.system("mount -t tmpfs tmpfs " + path) != 0:
                    return self.reply({"Err": "mount tmpfs failed"})
            with open(os.path.join(path, ".opts"), "w") as f:
                json.dump(opts, f)
            return self.reply({"Err": ""})
        if op == "VolumeDriver.Remove":
            if mounts.get(name):
                return self.reply({"Err": "volume in use"})
            os.system("umount " + path + " 2>/dev/null")
            for root, dirs, files in os.walk(path, topdown=False):
                for x in files:
                    os.remove(os.path.join(root, x))
                for x in dirs:
                    os.rmdir(os.path.join(root, x))
            if os.path.isdir(path):
                os.rmdir(path)
            return self.reply({"Err": ""})
        if op == "VolumeDriver.Mount":
            if not os.path.isdir(path):
                return self.reply({"Err": "no such volume"})
            mounts[name] = mounts.get(name, 0) + 1
            return self.reply({"Mountpoint": path, "Err": ""})
        if op == "VolumeDriver.Unmount":
            mounts[name] = max(0, mounts.get(name, 0) - 1)
            return self.reply({"Err": ""})
        if op in ("VolumeDriver.Path", "VolumeDriver.Get"):
            if not os.path.isdir(path):
                return self.reply({"Err": "no such volume"})
            if op == "VolumeDriver.Path":
                return self.reply({"Mountpoint": path, "Err": ""})
            return self.reply({"Volume": {"Name": name, "Mountpoint": path, "Status": {"mounts": mounts.get(name, 0)}}, "Err": ""})
        if op == "VolumeDriver.List":
            vols = sorted(os.listdir(ROOT)) if os.path.isdir(ROOT) else []
            return self.reply({"Volumes": [{"Name": v, "Mountpoint": os.path.join(ROOT, v)} for v in vols], "Err": ""})
        if op == "VolumeDriver.Capabilities":
            return self.reply({"Capabilities": {"Scope": "local"}})
        return self.reply({"Err": "unknown method " + op})


class S(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


os.makedirs(ROOT, exist_ok=True)
if os.path.exists(SOCK):
    os.remove(SOCK)
os.makedirs(os.path.dirname(SOCK), exist_ok=True)
S(SOCK, H).serve_forever()
