#!/usr/bin/env python3
"""Refresh the hosted-build allowlist from the pinned solana-verify release."""
import json
import re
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
(ROOT / "src/build/image_allowlist.json").write_text(json.dumps(output, indent=2) + "\n")
