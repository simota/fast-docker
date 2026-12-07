import hashlib
import io
import json
import sys
import tarfile

src, dst, name = sys.argv[1], sys.argv[2], sys.argv[3]
blobs = {}
with tarfile.open(src) as t:
    for m in t.getmembers():
        if m.isfile():
            blobs[m.name] = t.extractfile(m).read()

saved = json.loads(blobs["manifest.json"])[0]
config_digest = "sha256:" + saved["Config"].rsplit("/", 1)[1]


def blob(digest):
    return blobs["blobs/sha256/" + digest.split(":", 1)[1]]


def add(data):
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    blobs["blobs/sha256/" + digest.split(":", 1)[1]] = data
    return digest


def find_manifest(desc):
    data = blob(desc["digest"])
    doc = json.loads(data)
    if "manifests" in doc:
        for d in doc["manifests"]:
            if "blobs/sha256/" + d["digest"].split(":", 1)[1] in blobs:
                hit = find_manifest(d)
                if hit:
                    return hit
        return None
    return desc if doc["config"]["digest"] == config_digest else None


top = json.loads(blobs["index.json"])["manifests"][0]
real = find_manifest(top)
real_bytes = blob(real["digest"])
cfg = json.loads(blob(config_digest))
platform = {"architecture": cfg["architecture"], "os": cfg["os"]}
if cfg.get("variant"):
    platform["variant"] = cfg["variant"]
real_desc = {"mediaType": json.loads(real_bytes)["mediaType"], "digest": real["digest"], "size": len(real_bytes), "platform": platform}

statement = json.dumps({"_type": "https://in-toto.io/Statement/v0.1", "predicateType": "https://spdx.dev/Document", "subject": [{"name": "pkg:docker/x?platform=linux%2Farm64"}]}).encode()
att_config = b"{}"
att_manifest = json.dumps({
    "schemaVersion": 2,
    "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": add(att_config), "size": len(att_config)},
    "layers": [{"mediaType": "application/vnd.in-toto+json", "digest": add(statement), "size": len(statement)}],
}).encode()
att_desc = {
    "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "digest": add(att_manifest),
    "size": len(att_manifest),
    "annotations": {"vnd.docker.reference.digest": real["digest"], "vnd.docker.reference.type": "attestation-manifest"},
    "platform": {"architecture": "unknown", "os": "unknown"},
}
absent_desc = {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:" + "ab" * 32, "size": 500, "platform": {"architecture": "s390x", "os": "linux"}}
index = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [absent_desc, real_desc, att_desc]}).encode()
index_digest = add(index)
blobs["index.json"] = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [{
    "mediaType": "application/vnd.oci.image.index.v1+json",
    "digest": index_digest,
    "size": len(index),
    "annotations": {"io.containerd.image.name": "docker.io/library/" + name, "org.opencontainers.image.ref.name": name.rsplit(":", 1)[1]},
}]}).encode()
saved["RepoTags"] = [name]
blobs["manifest.json"] = json.dumps([saved]).encode()

with tarfile.open(dst, "w") as out:
    for path, data in blobs.items():
        info = tarfile.TarInfo(path)
        info.size = len(data)
        out.addfile(info, io.BytesIO(data))
print(index_digest)
