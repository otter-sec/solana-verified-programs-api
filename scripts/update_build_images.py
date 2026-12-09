#!/usr/bin/env python3
"""Refresh the hosted-build allowlist from the pinned solana-verify release.

With --check, exit non-zero if the committed allowlist differs from upstream
instead of rewriting it (used by CI).
"""
import json
import re
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION = re.search(r"^SOLANA_VERIFY=(v[\d.]+)$", (ROOT / "install-verify.sh").read_text(), re.M)[1]
BASE = f"https://raw.githubusercontent.com/solana-foundation/solana-verifiable-build/{VERSION}/src"


def source(name):
    with urllib.request.urlopen(f"{BASE}/{name}", timeout=30) as response:
        return response.read().decode()


image_source = source("image_config.rs")
images = {
    f"{major}.{minor}.{patch}": digest
    for major, minor, patch, digest in re.findall(
        r'm\.insert\(\((\d+), (\d+), (\d+)\), "(sha256:[0-9a-f]{64})"\);',
        image_source,
    )
}
legacy = set(re.findall(r'"(projectserum/build@sha256:[0-9a-f]{64})"', source("main.rs")))
if not images or len(images) != image_source.count("m.insert(") or len(legacy) != 1:
    raise SystemExit("Unexpected upstream image configuration; review the generator")
output = {"solana_verify_version": VERSION, "images": images, "legacy_image": legacy.pop()}
rendered = json.dumps(output, indent=2) + "\n"
path = ROOT / "src/build/image_allowlist.json"
if "--check" in sys.argv[1:]:
    if path.read_text() != rendered:
        raise SystemExit(
            f"{path.relative_to(ROOT)} does not match solana-verify {VERSION}; "
            "run python3 scripts/update_build_images.py and review the digest changes"
        )
    print(f"{path.relative_to(ROOT)} matches solana-verify {VERSION}")
else:
    path.write_text(rendered)
