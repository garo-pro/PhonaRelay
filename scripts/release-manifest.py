#!/usr/bin/env python3
"""Writes the package manifests that let clients skip unchanged libraries.

For every client archive `verbarelay-client-<label>-<target>.zip` in the
artifacts directory this script

* writes `verbarelay-app-<label>-<target>.zip`, the same archive without the
  native libraries (the executable and the text files only), and
* writes `verbarelay-manifest-<label>-<target>.json`, which lists every archive
  of that platform with the SHA-256 of each file in it.

The native engine (whisper/ggml) and the CUDA package are built from caches in
CI and rarely change between releases. The updater hashes the installed files,
compares them with the manifest and downloads the large archives only when one
of their files differs. The manifest is signed like every other asset.

Usage: scripts/release-manifest.py <artifacts dir> <label>
"""

import hashlib
import json
import sys
import zipfile
from pathlib import Path


def is_library(name: str) -> bool:
    base = name.rsplit("/", 1)[-1].lower()
    return base.endswith((".dll", ".so", ".dylib")) or ".so." in base


def file_hashes(archive: Path) -> dict:
    with zipfile.ZipFile(archive) as zf:
        return {
            info.filename: hashlib.sha256(zf.read(info)).hexdigest()
            for info in zf.infolist()
            if not info.is_dir()
        }


def write_app_archive(client: Path, app: Path) -> dict:
    """Copies the non-library entries, keeping their permissions."""
    files = {}
    with zipfile.ZipFile(client) as src, zipfile.ZipFile(app, "w", zipfile.ZIP_DEFLATED) as dst:
        for info in src.infolist():
            if info.is_dir() or is_library(info.filename):
                continue
            data = src.read(info)
            dst.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED)
            files[info.filename] = hashlib.sha256(data).hexdigest()
    return files


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    artifacts = Path(sys.argv[1])
    label = sys.argv[2]
    prefix = f"verbarelay-client-{label}-"
    clients = sorted(artifacts.glob(f"{prefix}*.zip"))
    if not clients:
        print(f"no client archives for {label} in {artifacts}", file=sys.stderr)
        return 1
    for client in clients:
        target = client.name[len(prefix) : -len(".zip")]
        app = artifacts / f"verbarelay-app-{label}-{target}.zip"
        app_files = write_app_archive(client, app)
        packages = {
            "client": {"asset": client.name, "files": file_hashes(client)},
            "app": {"asset": app.name, "files": app_files},
        }
        cuda = artifacts / f"verbarelay-cuda-{label}-{target}.zip"
        if cuda.exists():
            packages["cuda"] = {"asset": cuda.name, "files": file_hashes(cuda)}
        manifest = artifacts / f"verbarelay-manifest-{label}-{target}.json"
        manifest.write_text(
            json.dumps({"label": label, "target": target, "packages": packages}, indent=2, sort_keys=True) + "\n"
        )
        print(f"{manifest.name}: {', '.join(sorted(packages))}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
