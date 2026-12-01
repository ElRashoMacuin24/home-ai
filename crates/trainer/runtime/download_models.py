"""Fetch public model artifacts with resolved revision and content hashes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import urllib.request


def fetch_json(url):
    with urllib.request.urlopen(url, timeout=60) as source:
        return json.load(source)


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(8 * 1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def download(repo, destination, revision):
    metadata = fetch_json(f"https://huggingface.co/api/models/{repo}/revision/{revision}?blobs=true")
    revision = metadata["sha"]
    destination.mkdir(parents=True, exist_ok=True)
    files = []
    allowed = {"config.json", "generation_config.json", "tokenizer.json", "tokenizer_config.json", "vocab.json", "merges.txt", "model.safetensors", "model.safetensors.index.json"}
    for item in metadata["siblings"]:
        name = item["rfilename"]
        if name not in allowed and not (name.startswith("model-") and name.endswith(".safetensors")):
            continue
        path = destination / name
        expected = item.get("lfs", {}).get("sha256")
        size = item.get("size")
        if path.exists() and (size is None or path.stat().st_size == size) and (expected is None or sha256(path) == expected):
            digest = sha256(path)
        else:
            request = urllib.request.Request(f"https://huggingface.co/{repo}/resolve/{revision}/{name}", headers={"User-Agent": "HomeAI-local-training/1"})
            pending = path.with_suffix(path.suffix + ".download")
            with urllib.request.urlopen(request, timeout=120) as source, pending.open("wb") as target:
                while block := source.read(8 * 1024 * 1024):
                    target.write(block)
            digest = sha256(pending)
            if expected and digest != expected:
                raise ValueError(f"SHA-256 mismatch for {repo}/{name}")
            os.replace(pending, path)
        files.append({"path": name, "sha256": digest, "bytes": path.stat().st_size})
        print(f"Verified {repo}/{name}", flush=True)
    if not any(file["path"].endswith(".safetensors") for file in files):
        raise ValueError("model download contained no weight tensor files")
    manifest = {"repository": repo, "revision": revision, "files": files}
    (destination / "download-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    print(json.dumps(download(args.repo, args.output, args.revision), indent=2))
