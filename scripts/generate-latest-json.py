#!/usr/bin/env python3
"""Generate the Tauri updater manifest from the bundles of one release.

The build matrix uploads its bundles in parallel, then this script runs exactly
once in the downstream publish job. Keeping all `latest.json` writes in a single
job avoids the read-modify-write race tauri-action would otherwise hit when each
matrix leg updates the shared manifest.

Expects these files in the working directory:
  assets.txt  - one release asset name per line (from `gh release view`)
  sigs/       - every `<asset>.sig` file (from `gh release download`)

Environment:
  TAG       - release tag, e.g. "v0.0.17"
  REPO      - "owner/name"
  PUB_DATE  - ISO-8601 timestamp used as the manifest's pub_date
"""

from __future__ import annotations

import json
import os
import pathlib
import sys


def require_env(name: str) -> str:
    value = os.environ.get(name)
    if not value:
        sys.exit(f"missing env var: {name}")
    return value


def main() -> None:
    tag = require_env("TAG")
    repo = require_env("REPO")
    pub_date = require_env("PUB_DATE")
    version = tag[1:] if tag.startswith("v") else tag

    assets = [
        line.strip()
        for line in pathlib.Path("assets.txt").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    sig_dir = pathlib.Path("sigs")
    base_url = f"https://github.com/{repo}/releases/download/{tag}"

    def one(suffix: str, required: bool = True) -> str | None:
        matches = [asset for asset in assets if asset.endswith(suffix)]
        if len(matches) == 1:
            return matches[0]
        if not matches and not required:
            return None
        sys.exit(f"expected exactly one '{suffix}' asset, got: {matches}")

    def entry(asset: str) -> dict[str, str]:
        sig_path = sig_dir / f"{asset}.sig"
        if not sig_path.is_file():
            sys.exit(f"missing signature: {sig_path}")
        return {
            "signature": sig_path.read_text(encoding="utf-8").strip(),
            "url": f"{base_url}/{asset}",
        }

    # macOS always produces an app bundle; Linux and Windows formats depend on
    # the bundle config (AppImage/deb/rpm, MSI/NSIS).
    app = one(".app.tar.gz")
    exe = one(".exe", required=False)
    msi = one(".msi", required=False)
    appimage = one(".AppImage", required=False)
    deb = one(".deb", required=False)
    rpm = one(".rpm", required=False)

    if not (appimage or deb or rpm):
        sys.exit("no Linux updater artifact found (AppImage/deb/rpm)")
    if not (exe or msi):
        sys.exit("no Windows updater artifact found (exe/msi)")

    platforms: dict[str, dict[str, str]] = {
        "darwin-aarch64": entry(app),
        "darwin-aarch64-app": entry(app),
    }
    if appimage:
        platforms["linux-x86_64"] = entry(appimage)
        platforms["linux-x86_64-appimage"] = entry(appimage)
    if deb:
        platforms["linux-x86_64-deb"] = entry(deb)
    if rpm:
        platforms["linux-x86_64-rpm"] = entry(rpm)
    if msi:
        # Match tauri-action's default: the generic Windows key prefers MSI
        # when both MSI and NSIS installers are produced.
        platforms["windows-x86_64"] = entry(msi)
        platforms["windows-x86_64-msi"] = entry(msi)
    if exe:
        if not msi:
            platforms["windows-x86_64"] = entry(exe)
        platforms["windows-x86_64-nsis"] = entry(exe)

    latest = {
        "version": version,
        "notes": "See the assets to download the installer for your platform.",
        "pub_date": pub_date,
        "platforms": platforms,
    }

    pathlib.Path("latest.json").write_text(
        json.dumps(latest, indent=2) + "\n", encoding="utf-8"
    )
    print(json.dumps(latest, indent=2))


if __name__ == "__main__":
    main()
