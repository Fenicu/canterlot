"""Независимые чтения напрямую из Distribution по тегу и по дайджестам."""

import hashlib
import http.client
import json
import sys
import time
from pathlib import Path

HOST = "127.0.0.1"
REPOSITORY = "lab/calibration"
TAG = "sample"


def read_object(port, kind, path, expected, accept):
    connection = http.client.HTTPConnection(HOST, port, timeout=10)
    start = time.monotonic_ns()
    body_hash = hashlib.sha256()
    size = 0
    try:
        connection.request("GET", f"/v2/{REPOSITORY}/{path}", headers={"Accept": accept})
        with connection.getresponse() as response:
            while block := response.read(1024 * 1024):
                size += len(block)
                body_hash.update(block)
            content_type = response.getheader("Content-Type", "").split(";", 1)[0]
            actual = f"sha256:{body_hash.hexdigest()}"
            if response.status == 404:
                result = "missing"
            elif response.status != 200:
                result = "http_error"
            elif size != expected["size"] or actual != expected["digest"]:
                result = "different"
            elif kind.startswith("manifest") and content_type != accept:
                result = "different_media_type"
            else:
                result = "matching"
            return {"kind": kind, "method": "GET", "path": path, "http": response.status,
                    "bytes": size, "digest": actual, "expected_bytes": expected["size"],
                    "expected_digest": expected["digest"], "content_type": content_type,
                    "result": result, "start_ns": start, "end_ns": time.monotonic_ns()}
    finally:
        connection.close()


def main(port):
    manifest, config, layers = (json.loads(Path("/sealed/identity.json").read_text())["objects"][key]
                                for key in ("manifest", "config", "layers"))
    targets = [
        ("manifest_tag", f"manifests/{TAG}", manifest, manifest["mediaType"]),
        ("manifest_digest", f"manifests/{manifest['digest']}", manifest, manifest["mediaType"]),
        ("config", f"blobs/{config['digest']}", config, "application/octet-stream"),
    ]
    targets.extend((f"layer_{index}", f"blobs/{layer['digest']}", layer, "application/octet-stream")
                   for index, layer in enumerate(layers))
    try:
        observed = [read_object(port, *target) for target in targets]
    except (OSError, http.client.HTTPException) as error:
        print(f"Receiver read failed: {error}", file=sys.stderr)
        return 2
    print(json.dumps(observed))
    if any(item["result"] == "http_error" for item in observed):
        return 2
    return int(any(item["result"] != "matching" for item in observed))


if __name__ == "__main__":
    sys.exit(main(int(sys.argv[1])))
