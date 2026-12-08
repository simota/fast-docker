import json
import sys
import tarfile

archive = tarfile.open(sys.argv[1])
blobs = {m.name.rsplit("/", 1)[1]: archive.extractfile(m).read() for m in archive.getmembers() if m.isfile() and m.name.startswith("blobs/")}


def blob(digest):
    return json.loads(blobs[digest.split(":", 1)[1]])


index = blob(json.loads(archive.extractfile("index.json").read())["manifests"][0]["digest"])
image = [m for m in index["manifests"] if m["platform"]["os"] != "unknown"][0]["digest"]
for entry in index["manifests"]:
    kind = entry.get("annotations", {}).get("vnd.docker.reference.type")
    print("entry", entry["platform"]["os"], kind)
    if kind != "attestation-manifest":
        continue
    manifest = blob(entry["digest"])
    statement = blob(manifest["layers"][0]["digest"])
    print("references image", entry["annotations"]["vnd.docker.reference.digest"] == image, manifest["subject"]["digest"] == image)
    print("artifact", manifest["artifactType"], manifest["config"]["mediaType"], manifest["config"]["data"], manifest["layers"][0]["mediaType"], manifest["layers"][0]["annotations"])
    print("statement", statement["_type"], statement["predicateType"], [s["name"] for s in statement["subject"]], statement["subject"][0]["digest"]["sha256"] == image.split(":", 1)[1])
    definition = statement["predicate"]["buildDefinition"]
    print("dependencies", [d["uri"] for d in definition["resolvedDependencies"]])
    print("parameters", definition["buildType"], definition["externalParameters"]["configSource"], definition["externalParameters"]["request"]["frontend"], definition["internalParameters"]["targetPlatform"])
