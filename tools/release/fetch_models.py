"""Fetch prebuilt Pyn language and reranker models from a GitHub Release."""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MODELS_DIR = ROOT / "models"
REQUIRED_MODELS = ("ime_model.bin", "reranker.bin")
MIN_MODEL_BYTES = 1_000_000


def gh_json(endpoint: str) -> object:
    """Call `gh api <endpoint>` and parse its JSON response."""
    res = subprocess.run(
        ["gh", "api", endpoint],
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode != 0:
        msg = res.stderr.strip() or res.stdout.strip() or f"exit code {res.returncode}"
        raise RuntimeError(f"gh api {endpoint} failed: {msg}")
    return json.loads(res.stdout)


def has_models(release: dict) -> bool:
    """Return True if the release carries both direct model binaries or a Windows release zip."""
    names = [a.get("name", "") for a in release.get("assets", [])]
    if all(m in names for m in REQUIRED_MODELS):
        return True
    return any(n.startswith("Pyn-") and n.endswith("-windows.zip") for n in names)


def resolve_models_tag(repo: str, explicit_tag: str, exclude_tag: str) -> str:
    """Resolve which release tag to download models from."""
    tag = explicit_tag.strip()
    if tag:
        return tag

    releases = gh_json(f"repos/{repo}/releases?per_page=30")
    if not isinstance(releases, list):
        raise RuntimeError(f"unexpected releases payload for {repo}")

    candidates = [r for r in releases if isinstance(r, dict) and not r.get("draft")]

    for r in candidates:
        if r.get("tag_name") == "models-latest" and has_models(r):
            return "models-latest"

    for r in candidates:
        t = r.get("tag_name", "")
        if not t or t == exclude_tag or t == "nightly" or r.get("prerelease"):
            continue
        if has_models(r):
            return t

    for r in candidates:
        t = r.get("tag_name", "")
        if not t or t == exclude_tag:
            continue
        if has_models(r):
            return t

    sys.exit(
        f"no release in {repo} contains both models or a Pyn-*-windows.zip asset "
        f"(excluded={exclude_tag!r})"
    )


def download_release_asset(repo: str, tag: str, patterns: list[str], dest_dir: Path) -> None:
    """Download matching release assets into dest_dir using `gh release download`."""
    cmd = ["gh", "release", "download", tag, "--repo", repo, "-D", str(dest_dir), "--clobber"]
    for pat in patterns:
        cmd.extend(["-p", pat])
    subprocess.run(cmd, check=True)


def extract_models_from_zip(zip_path: Path, dest_dir: Path) -> None:
    """Extract only `models/ime_model.bin` and `models/reranker.bin` safely into dest_dir."""
    found: set[str] = set()
    with zipfile.ZipFile(zip_path, "r") as zf:
        for info in zf.infolist():
            if info.is_dir():
                continue
            norm = info.filename.replace("\\", "/").lstrip("/")
            for target in REQUIRED_MODELS:
                suffix = f"models/{target}"
                if norm == suffix or norm.endswith(f"/{suffix}"):
                    out_path = dest_dir / target
                    with zf.open(info, "r") as src, out_path.open("wb") as dst:
                        shutil.copyfileobj(src, dst)
                    found.add(target)
                    break
            if len(found) == len(REQUIRED_MODELS):
                break
    missing = [m for m in REQUIRED_MODELS if m not in found]
    if missing:
        sys.exit(f"missing {missing} inside {zip_path.name}")


def fetch_models(repo: str, tag: str) -> None:
    """Download `ime_model.bin` and `reranker.bin` from `tag` into `models/`."""
    release = gh_json(f"repos/{repo}/releases/tags/{tag}")
    if not isinstance(release, dict):
        sys.exit(f"release {tag!r} not found in {repo}")
    names = [a.get("name", "") for a in release.get("assets", [])]

    MODELS_DIR.mkdir(parents=True, exist_ok=True)
    if all(m in names for m in REQUIRED_MODELS):
        print(f"Downloading direct model assets from {repo}@{tag}...", flush=True)
        download_release_asset(repo, tag, list(REQUIRED_MODELS), MODELS_DIR)
    else:
        win_zips = [n for n in names if n.startswith("Pyn-") and n.endswith("-windows.zip")]
        if not win_zips:
            sys.exit(f"release {tag!r} in {repo} has neither direct models nor Pyn-*-windows.zip")
        zip_name = win_zips[0]
        print(f"Extracting models from {repo}@{tag} ({zip_name})...", flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            download_release_asset(repo, tag, [zip_name], tmp_dir)
            extract_models_from_zip(tmp_dir / zip_name, MODELS_DIR)

    for target in REQUIRED_MODELS:
        path = MODELS_DIR / target
        if not path.is_file():
            sys.exit(f"missing fetched model: {path}")
        size = path.stat().st_size
        if size <= MIN_MODEL_BYTES:
            sys.exit(f"fetched model {path} unexpectedly small ({size} bytes)")
        print(f"Ready: {path} ({size:,} bytes)", flush=True)


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--repo", required=True, help="GitHub repository in owner/name form")
    p.add_argument("--tag", default="", help="Explicit release tag carrying the models")
    p.add_argument("--exclude-tag", default="", help="Release tag to skip during auto-resolution")
    p.add_argument("--resolve-only", action="store_true", help="Print resolved tag and exit")
    args = p.parse_args()

    resolved = resolve_models_tag(args.repo, args.tag, args.exclude_tag)
    if args.resolve_only:
        print(resolved)
        return
    fetch_models(args.repo, resolved)


if __name__ == "__main__":
    main()
