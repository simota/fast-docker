import base64
import ipaddress
import json
import os
import socketserver
import subprocess
import sys
from http.server import BaseHTTPRequestHandler

MODE = sys.argv[1]
SOCK = sys.argv[2]
nets = {}
pools = {}


def sh(*args):
    subprocess.run(args, check=True)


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
        op = self.path.strip("/")
        try:
            self.reply(getattr(self, MODE)(op, req))
        except Exception as e:
            self.reply({"Err": str(e)})

    def net(self, op, req):
        if op == "Plugin.Activate":
            return {"Implements": ["NetworkDriver"]}
        if op == "NetworkDriver.GetCapabilities":
            return {"Scope": "local", "ConnectivityScope": "local"}
        if op == "NetworkDriver.CreateNetwork":
            nid = req["NetworkID"]
            br = "pbr" + nid[:8]
            gw = req["IPv4Data"][0]["Gateway"]
            sh("ip", "link", "add", br, "type", "bridge")
            sh("ip", "addr", "add", gw, "dev", br)
            sh("ip", "link", "set", br, "up")
            nets[nid] = {"bridge": br, "gateway": gw.split("/")[0]}
            return {}
        if op == "NetworkDriver.DeleteNetwork":
            br = "pbr" + req["NetworkID"][:8]
            subprocess.run(["ip", "link", "del", br])
            nets.pop(req["NetworkID"], None)
            return {}
        if op == "NetworkDriver.CreateEndpoint":
            return {"Interface": {}}
        if op == "NetworkDriver.Join":
            eid = req["EndpointID"]
            br = "pbr" + req["NetworkID"][:8]
            host, cont = "ph" + eid[:8], "pc" + eid[:8]
            sh("ip", "link", "add", host, "type", "veth", "peer", "name", cont)
            sh("ip", "link", "set", host, "master", br)
            sh("ip", "link", "set", host, "up")
            gw = nets.get(req["NetworkID"], {}).get("gateway", "")
            return {"InterfaceName": {"SrcName": cont, "DstPrefix": "eth"}, "Gateway": gw}
        if op == "NetworkDriver.Leave":
            subprocess.run(["ip", "link", "del", "ph" + req["EndpointID"][:8]])
            return {}
        if op in ("NetworkDriver.DeleteEndpoint", "NetworkDriver.ProgramExternalConnectivity", "NetworkDriver.RevokeExternalConnectivity", "NetworkDriver.DiscoverNew", "NetworkDriver.DiscoverDelete"):
            return {}
        if op == "NetworkDriver.EndpointOperInfo":
            return {"Value": {}}
        return {"Err": "unknown " + op}

    def ipam(self, op, req):
        if op == "Plugin.Activate":
            return {"Implements": ["IpamDriver"]}
        if op == "IpamDriver.GetCapabilities":
            return {"RequiresMACAddress": False}
        if op == "IpamDriver.GetDefaultAddressSpaces":
            return {"LocalDefaultAddressSpace": "plocal", "GlobalDefaultAddressSpace": "pglobal"}
        if op == "IpamDriver.RequestPool":
            pool = req.get("Pool") or "10.123.0.0/24"
            pid = "pool-" + pool.replace("/", "_")
            pools[pid] = {"net": ipaddress.ip_network(pool), "used": set()}
            return {"PoolID": pid, "Pool": pool, "Data": {}}
        if op == "IpamDriver.ReleasePool":
            pools.pop(req["PoolID"], None)
            return {}
        if op == "IpamDriver.RequestAddress":
            p = pools[req["PoolID"]]
            want = req.get("Address")
            if want:
                addr = ipaddress.ip_address(want)
            else:
                addr = next(h for h in list(p["net"].hosts())[9:] if str(h) not in p["used"])
            p["used"].add(str(addr))
            return {"Address": "%s/%d" % (addr, p["net"].prefixlen), "Data": {}}
        if op == "IpamDriver.ReleaseAddress":
            p = pools.get(req["PoolID"])
            if p:
                p["used"].discard(req.get("Address", ""))
            return {}
        return {"Err": "unknown " + op}

    def authz(self, op, req):
        if op == "Plugin.Activate":
            return {"Implements": ["authz"]}
        if op == "AuthZPlugin.AuthZReq":
            body = base64.b64decode(req.get("RequestBody") or b"").decode(errors="ignore")
            if "deny-me" in req.get("RequestURI", "") or "deny-me" in body:
                return {"Allow": False, "Msg": "deny-me is not allowed"}
            return {"Allow": True}
        if op == "AuthZPlugin.AuthZRes":
            return {"Allow": True}
        return {"Err": "unknown " + op}


class S(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


if os.path.exists(SOCK):
    os.remove(SOCK)
os.makedirs(os.path.dirname(SOCK), exist_ok=True)
S(SOCK, H).serve_forever()
