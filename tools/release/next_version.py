"""Compute the next formal SemVer release tag (`vX.Y.Z`) for automated main-branch releases."""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")


def read_cargo_version() -> tuple[int, int, int]:
    """Read `[workspace.package].version` from `Cargo.toml` as `(major, minor, patch)`."""
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'\[workspace\.package\][^\[]*?version\s*=\s*"([^"]+)"', text, re.S)
    if not m:
        sys.exit("cannot read [workspace.package] version from Cargo.toml")
    raw = m.group(1).strip()
    vm = re.match(r"^(\d+)\.(\d+)\.(\d+)$", raw)
    if not vm:
        sys.exit(f"Cargo.toml version is not X.Y.Z: {raw!r}")
    return int(vm.group(1)), int(vm.group(2)), int(vm.group(3))


def gh_api_optional(endpoint: str) -> object | None:
    """Call `gh api <endpoint>`, returning None on 404/empty response."""
    res = subprocess.run(
        ["gh", "api", endpoint],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode != 0:
        combined = f"{res.stderr}\n{res.stdout}"
        if "404" in combined or "Not Found" in combined:
            return None
        raise RuntimeError(f"gh api {endpoint} failed: {combined.strip()}")
    body = res.stdout.strip()
    if not body:
        return None
    return json.loads(body)


def existing_semver_tags(repo: str) -> list[tuple[int, int, int]]:
    """Collect all existing `vX.Y.Z` tags from non-draft releases and git tag refs."""
    tags: set[str] = set()

    releases = gh_api_optional(f"repos/{repo}/releases?per_page=100")
    if isinstance(releases, list):
        for r in releases:
            if isinstance(r, dict) and not r.get("draft"):
                t = r.get("tag_name")
                if isinstance(t, str):
                    tags.add(t.strip())

    refs = gh_api_optional(f"repos/{repo}/git/matching-refs/tags/v")
    if isinstance(refs, list):
        for ref_obj in refs:
            if isinstance(ref_obj, dict):
                ref = ref_obj.get("ref", "")
                if isinstance(ref, str) and ref.startswith("refs/tags/"):
                    tags.add(ref[len("refs/tags/"):].strip())

    versions: list[tuple[int, int, int]] = []
    for t in tags:
        m = SEMVER_RE.match(t)
        if m:
            versions.append((int(m.group(1)), int(m.group(2)), int(m.group(3))))
    return versions


def compute_next_tag(repo: str) -> str:
    """Return `v{cargo}` if newer than all existing tags, else bump highest patch."""
    cargo_ver = read_cargo_version()
    existing = existing_semver_tags(repo)
    if not existing or cargo_ver > max(existing):
        maj, min_, pat = cargo_ver
        return f"v{maj}.{min_}.{pat}"
    maj, min_, pat = max(existing)
    return f"v{maj}.{min_}.{pat + 1}"


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--repo", required=True, help="GitHub repository in owner/name form")
    args = p.parse_args()
    print(compute_next_tag(args.repo))


if __name__ == "__main__":
    main()
