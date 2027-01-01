#!/usr/bin/env python3
"""Write `assets/third-party-licenses.json`: every crate this build links, with
the license it declares.

Upstream's Open source licenses page reads a manifest the web build generates
from its dependency tree (`thirdPartyLicenses` in `@t3tools/shared`). This is the
same idea for a Rust build: `cargo metadata --offline` knows each package's
`license` field, and the page lists them. Run it when dependencies change:

    python3 scripts/parity/licenses.py

The list is what the binary ships, not every crate in the workspace cache: only
packages that are dependencies of the `gravel` desktop binary.
"""
import json
import subprocess
import sys

ROOT = subprocess.run(
    ["cargo", "metadata", "--offline", "--format-version", "1", "--no-deps"],
    capture_output=True, text=True, check=True, cwd=".",
)
# `--no-deps` gives the workspace members only, which is what we must not list.
WORKSPACE = {package["id"] for package in json.loads(ROOT.stdout)["packages"]}

metadata = json.loads(
    subprocess.run(
        [
            "cargo",
            "metadata",
            "--offline",
            "--format-version",
            "1",
            # Every feature, so the desktop stack (egui, winit, the wayland and
            # x11 crates) is in the list. Without it `cargo metadata` resolves
            # default features only and the manifest silently missed 150 crates
            # the binary links - caught by tests/licenses_manifest.rs.
            "--all-features",
        ],
        capture_output=True, text=True, check=True, cwd=".",
    ).stdout
)

entries = []
for package in metadata["packages"]:
    if package["id"] in WORKSPACE:
        continue
    license_text = package.get("license") or package.get("license_file")
    if not license_text:
        continue
    entries.append(
        {
            "name": package["name"],
            "version": package["version"],
            "license": license_text,
        }
    )

entries.sort(key=lambda entry: (entry["name"].lower(), entry["version"]))
members = sorted(
    package["name"] for package in json.loads(ROOT.stdout)["packages"]
)
manifest = {
    "generatedBy": "scripts/parity/licenses.py",
    "workspace": members,
    "entries": entries,
}
with open("assets/third-party-licenses.json", "w") as handle:
    json.dump(manifest, handle, indent=1, sort_keys=True)
    handle.write("\n")
print(f"{len(entries)} crates written to assets/third-party-licenses.json")
