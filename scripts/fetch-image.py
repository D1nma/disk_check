#!/usr/bin/env python3
"""Unpack a public Docker Hub image, without Docker.

    python3 -I scripts/fetch-image.py debian@sha256:<digest> <new directory>

Every file is checked against the digest that names it, so the digest given
here pins the whole image. A tag instead of a digest (debian:12-slim) is
accepted to find out the current digest, which is printed.
"""
import hashlib
import json
import os
import platform
import subprocess
import sys

ACCEPT = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])
ARCH = {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()]


def get(url, headers=None):
    # curl does not forward the Authorization header to the storage host
    # a blob download redirects to. urllib does, and that host answers 400.
    args = ["curl", "-fsSL", "--retry", "3", "--max-time", "300", "--config", "-", url]
    config = "".join("header = " + json.dumps(f"{k}: {v}") + "\n" for k, v in (headers or {}).items())
    return subprocess.run(args, input=config.encode(), stdout=subprocess.PIPE, check=True).stdout


def main():
    image, dest = sys.argv[1:]
    repo, _, ref = image.partition("@") if "@" in image else image.partition(":")
    repo = "library/" + repo
    token = json.loads(get(
        f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"))["token"]

    def fetch(kind, name):
        body = get(f"https://registry-1.docker.io/v2/{repo}/{kind}/{name}",
                   {"Authorization": "Bearer " + token, "Accept": ACCEPT})
        digest = "sha256:" + hashlib.sha256(body).hexdigest()
        if name.startswith("sha256:") and name != digest:
            sys.exit(f"fetch-image: {name}: got {digest}")
        return body, digest

    index, digest = fetch("manifests", ref)
    print(f"{image}: {digest}", file=sys.stderr)
    child = next(m["digest"] for m in json.loads(index)["manifests"]
                 if m["platform"]["architecture"] == ARCH and m["platform"]["os"] == "linux")
    layers = json.loads(fetch("manifests", child)[0])["layers"]
    if len(layers) != 1:
        sys.exit(f"fetch-image: {len(layers)} layers, only base images are supported")
    os.mkdir(dest)
    subprocess.run(["tar", "-xz", "--no-same-owner", "-C", dest], input=fetch("blobs", layers[0]["digest"])[0], check=True)


if __name__ == "__main__":
    main()
