"""Release version helpers for CI (.github/workflows/release.yml).

Formal releases are published only when a `vX.Y.Z` tag is pushed; pushes to main build artifacts
without bumping any version number.

    python tools/release/next_version.py --cargo-version
        print the `[workspace.package]` version from Cargo.toml (base of development builds)
    python tools/release/next_version.py --repo OWNER/NAME --check-tag vX.Y.Z
        validate a release tag (canonical vX.Y.Z, newer than every other release/tag); print X.Y.Z
    python tools/release/next_version.py --repo OWNER/NAME
        suggest the next tag to push (Cargo.toml version if unreleased, else highest patch + 1)
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SEMVER_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
# Release tags must be canonical: no leading zeros and no pre-release/build suffix.
STRICT_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")

Version = tuple[int, int, int]


def fmt(v: Version) -> str:
    return f"{v[0]}.{v[1]}.{v[2]}"


def read_cargo_version() -> Version:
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


def gh_api_lines(endpoint: str, jq: str) -> list[str]:
    """Run `gh api --paginate <endpoint> --jq <jq>`: one line per item, [] on 404."""
    res = subprocess.run(
        ["gh", "api", "--paginate", endpoint, "--jq", jq],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode != 0:
        combined = f"{res.stderr}\n{res.stdout}"
        if "404" in combined or "Not Found" in combined:
            return []
        raise RuntimeError(f"gh api {endpoint} failed: {combined.strip()}")
    return [line.strip() for line in res.stdout.splitlines() if line.strip()]


def existing_semver_tags(repo: str) -> dict[str, Version]:
    """All `vX.Y.Z` names among non-draft releases and git tags, mapped to their version."""
    names = set(
        gh_api_lines(f"repos/{repo}/releases?per_page=100", ".[] | select(.draft | not) | .tag_name")
    )
    for ref in gh_api_lines(f"repos/{repo}/git/matching-refs/tags/v", ".[].ref"):
        if ref.startswith("refs/tags/"):
            names.add(ref[len("refs/tags/"):])
    versions: dict[str, Version] = {}
    for name in names:
        m = SEMVER_RE.match(name)
        if m:
            versions[name] = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
    return versions


def check_release_tag(repo: str, tag: str) -> str:
    """Validate `tag` for a formal release and return its bare version `X.Y.Z`.

    The tag itself is ignored when comparing, so re-running the workflow for a tag still passes.
    """
    m = STRICT_TAG_RE.match(tag)
    if not m:
        sys.exit(f"release tag must look like vX.Y.Z (e.g. v0.3.0), got {tag!r}")
    version = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
    others = {name: v for name, v in existing_semver_tags(repo).items() if name != tag}
    if others:
        newest_name, newest = max(others.items(), key=lambda kv: kv[1])
        if version <= newest:
            sys.exit(f"{tag} is not newer than the existing {newest_name}; push a higher vX.Y.Z tag")
    return fmt(version)


def suggest_next_tag(repo: str) -> str:
    """Return `v{cargo}` if newer than all existing tags, else the highest tag with patch + 1."""
    cargo = read_cargo_version()
    existing = list(existing_semver_tags(repo).values())
    if not existing or cargo > max(existing):
        return f"v{fmt(cargo)}"
    maj, min_, pat = max(existing)
    return f"v{maj}.{min_}.{pat + 1}"


def main() -> None:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--repo", help="GitHub repository in owner/name form")
    p.add_argument("--check-tag", metavar="TAG", help="validate a release tag and print its version")
    p.add_argument("--cargo-version", action="store_true", help="print the Cargo.toml version")
    args = p.parse_args()
    if args.cargo_version:
        print(fmt(read_cargo_version()))
        return
    if not args.repo:
        p.error("--repo is required")
    if args.check_tag is not None:
        print(check_release_tag(args.repo, args.check_tag.strip()))
    else:
        print(suggest_next_tag(args.repo))


if __name__ == "__main__":
    main()
