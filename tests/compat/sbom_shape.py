import json
import sys
import tarfile

archive = tarfile.open(sys.argv[1])
blobs = {m.name.rsplit("/", 1)[1]: archive.extractfile(m).read() for m in archive.getmembers() if m.isfile() and m.name.startswith("blobs/")}


def blob(digest):
    return json.loads(blobs[digest.split(":", 1)[1]])


index = blob(json.loads(archive.extractfile("index.json").read())["manifests"][0]["digest"])
image = [m for m in index["manifests"] if m["platform"]["os"] != "unknown"][0]["digest"]
attestation = [m for m in index["manifests"] if m.get("annotations", {}).get("vnd.docker.reference.type") == "attestation-manifest"][0]
manifest = blob(attestation["digest"])
for layer in manifest["layers"]:
    statement = blob(layer["digest"])
    predicate = statement["predicate"]
    print("layer", layer["annotations"]["in-toto.io/predicate-type"], statement["predicateType"], [s["name"] for s in statement["subject"]], statement["subject"][0]["digest"]["sha256"] == image.split(":", 1)[1])
    if statement["predicateType"] == "https://spdx.dev/Document":
        print("spdx", predicate["spdxVersion"], predicate["dataLicense"], sorted(p["name"] for p in predicate["packages"] if p.get("SPDXID", "").startswith("SPDXRef-Package-apk")))
