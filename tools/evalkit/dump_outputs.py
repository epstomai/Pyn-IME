"""Dump an engine's raw convert replies for every case of some suites, one JSON line per case.

Used to check that a change leaves output byte-for-byte unchanged (e.g. fuzzy pinyin and typo
correction switched off), including the rich decoder used by TSF / Android (`ime-cli --rich`):

    python tools/evalkit/dump_outputs.py --cmd "target/release/ime-cli.exe --jsonl" --out a.jsonl
    python tools/evalkit/dump_outputs.py --cmd "target/release/ime-cli.exe --jsonl --rich" --out b.jsonl
    python tools/evalkit/dump_outputs.py --compare a.jsonl b.jsonl

Only context + convert are sent (no commits), so learning never changes the output.
"""
from __future__ import annotations

import argparse
import json
import shlex
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SETS = ROOT / "eval" / "sets"
DEFAULT_SUITES = ["function_words", "incremental", "abbrev", "precedence", "de_grammar", "general",
                  "modern_orthography", "typing_habits"]


def load_cases(suites: list[str]) -> list[dict]:
    cases = []
    for name in suites:
        path = SETS / f"{name}.jsonl"
        if not path.exists():
            continue
        with path.open(encoding="utf-8") as handle:
            cases += [json.loads(line) for line in handle if line.strip()]
    return cases


def dump(cmd: str, suites: list[str], out: Path, n: int) -> None:
    command = shlex.split(cmd)
    program = Path(command[0])
    if program.exists():
        command[0] = str(program.resolve())
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            encoding="utf-8", bufsize=1)

    def call(request: dict) -> str:
        proc.stdin.write(json.dumps(request, ensure_ascii=False) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(f"engine exited on {request!r}")
        return line.rstrip("\n")

    call({"op": "hello"})
    call({"op": "reset"})
    started = time.time()
    cases = load_cases(suites)
    with out.open("w", encoding="utf-8", newline="\n") as handle:
        for case in cases:
            call({"op": "context", "segments": case["context"]})
            reply = call({"op": "convert", "keys": case["keys"], "n": n})
            handle.write(json.dumps({"id": case["id"], "keys": case["keys"],
                                     "reply": json.loads(reply)}, ensure_ascii=False) + "\n")
    call({"op": "bye"})
    proc.stdin.close()
    proc.wait(timeout=10)
    print(f"{len(cases)} cases -> {out} ({time.time() - started:.1f}s)")


def compare(a: Path, b: Path, show: int) -> int:
    rows_a = [json.loads(line) for line in a.read_text(encoding="utf-8").splitlines() if line]
    rows_b = [json.loads(line) for line in b.read_text(encoding="utf-8").splitlines() if line]
    by_b = {row["id"]: row for row in rows_b}
    differ = [row for row in rows_a if by_b.get(row["id"], {}).get("reply") != row["reply"]]
    missing = len(rows_a) - sum(1 for row in rows_a if row["id"] in by_b)
    print(f"{len(rows_a)} vs {len(rows_b)} cases: {len(differ)} differ, {missing} missing")
    for row in differ[:show]:
        other = by_b.get(row["id"], {}).get("reply")
        print(f"- {row['id']} {row['keys']}\n    a: {row['reply'].get('candidates')}\n"
              f"    b: {other.get('candidates') if other else None}")
    return 1 if differ or missing else 0


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--cmd")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--suites", nargs="*", default=DEFAULT_SUITES)
    parser.add_argument("--n", type=int, default=10)
    parser.add_argument("--compare", nargs=2, type=Path)
    parser.add_argument("--show", type=int, default=20)
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    if args.compare:
        raise SystemExit(compare(*args.compare, args.show))
    if not args.cmd or not args.out:
        raise SystemExit("--cmd and --out are required (or use --compare A B)")
    dump(args.cmd, args.suites, args.out, args.n)


if __name__ == "__main__":
    main()
