#!/usr/bin/env python3
"""File-size gate: no non-test, non-generated Rust source file under
`crates/*/src` grows past 2,000 lines (AGENTS.md "Style and structure").

The files already over the limit are listed in ALLOWLIST with their line
count when the gate was added. An allowlisted file may shrink (the gate notes the lower count) but not grow;
once it is back under the limit its entry must go (the gate says so), so the
list only ever gets shorter.

Test files (`tests.rs`, `*_tests.rs`, anything under a `tests/` directory)
and generated files (a name containing `generated`, or an `@generated`
marker in the first lines) are exempt.

Usage: scripts/file_size_gate.py [repo root]
"""

import sys
from pathlib import Path

LIMIT = 2000

# path -> line count when allowlisted. Lower a number when a file shrinks;
# delete the entry when the file is at or under LIMIT.
ALLOWLIST = {
}


def is_test(path: Path) -> bool:
    return path.name == "tests.rs" or path.name.endswith("_tests.rs") or "tests" in path.parts


def is_generated(path: Path, head: list[str]) -> bool:
    return "generated" in path.name or any("@generated" in line for line in head)


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
    failures = []
    notes = []
    seen = set()
    for path in sorted(root.glob("crates/*/src/**/*.rs")):
        rel = path.relative_to(root)
        relative_to_src = Path(*rel.parts[3:])
        if is_test(relative_to_src):
            continue
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        if is_generated(rel, lines[:5]):
            continue
        count = len(lines)
        key = rel.as_posix()
        allowed = ALLOWLIST.get(key)
        if allowed is not None:
            seen.add(key)
            if count > allowed:
                failures.append(
                    f"{key}: {count} lines, grew past its allowlisted {allowed}; "
                    f"split it by responsibility instead of growing it"
                )
            elif count <= LIMIT:
                failures.append(
                    f"{key}: {count} lines, now within the {LIMIT}-line limit; "
                    f"delete its entry from ALLOWLIST in {Path(__file__).name}"
                )
            elif count < allowed:
                notes.append(f"{key}: shrank to {count} lines; its ALLOWLIST entry ({allowed}) can drop to {count}")
        elif count > LIMIT:
            failures.append(
                f"{key}: {count} lines, over the {LIMIT}-line limit (AGENTS.md \"Style and structure\"); "
                f"split it by responsibility"
            )
    for key in sorted(set(ALLOWLIST) - seen):
        failures.append(f"{key}: allowlisted but missing; delete its entry from ALLOWLIST")
    for note in notes:
        print(f"note: {note}")
    if failures:
        print("file-size gate failed:", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        return 1
    print(f"file-size gate: ok ({len(ALLOWLIST)} allowlisted files over {LIMIT} lines)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
