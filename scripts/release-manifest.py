#!/usr/bin/env python3
"""Writes the package manifests that let clients skip unchanged libraries.

For every client archive `phonarelay-client-<label>-<target>.zip` in the
artifacts directory this script

* writes `phonarelay-app-<label>-<target>.zip`, the same archive without the
  native engine (the executable and the text files only), and
* writes `phonarelay-manifest-<label>-<target>.json`, which lists every archive
  of that platform with the SHA-256 of each file in it.

The native engine (Piper, espeak-ng and onnxruntime) is built from a cache in CI
and rarely changes between releases. The updater hashes the installed files,
compares them with the manifest and downloads the large archive only when one of
its engine files differs. The manifest is signed like every other asset.

Usage: scripts/release-manifest.py <artifacts dir> <label>
"""

import hashlib
import json
import sys
import zipfile
from pathlib import Path


def is_engine_file(name: str) -> bool:
    """Libraries, the pronunciation data and the engine's licences."""
    if name.startswith(("espeak-ng-data/", "licenses/")):
        return True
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
    """Copies the entries that are not part of the engine, keeping their permissions."""
    files = {}
    with zipfile.ZipFile(client) as src, zipfile.ZipFile(app, "w", zipfile.ZIP_DEFLATED) as dst:
        for info in src.infolist():
            if info.is_dir() or is_engine_file(info.filename):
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
    prefix = f"phonarelay-client-{label}-"
    clients = sorted(artifacts.glob(f"{prefix}*.zip"))
    if not clients:
        print(f"no client archives for {label} in {artifacts}", file=sys.stderr)
        return 1
    for client in clients:
        target = client.name[len(prefix) : -len(".zip")]
        app = artifacts / f"phonarelay-app-{label}-{target}.zip"
        app_files = write_app_archive(client, app)
        packages = {
            "client": {"asset": client.name, "files": file_hashes(client)},
            "app": {"asset": app.name, "files": app_files},
        }
        manifest = artifacts / f"phonarelay-manifest-{label}-{target}.json"
        manifest.write_text(
            json.dumps({"label": label, "target": target, "packages": packages}, indent=2, sort_keys=True) + "\n"
        )
        print(f"{manifest.name}: {', '.join(sorted(packages))}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
