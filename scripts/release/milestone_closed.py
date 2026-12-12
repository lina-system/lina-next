"""Fails a release tag that docs/versioning.md does not allow yet.

Usage: milestone_closed.py <version> --tags <file> --notes <file> < milestones.json

milestones.json is the GitHub milestones API (state=all), --tags a file with the repository's tags one per line, and
--notes the release notes `docs/releases/<version>.md` of the tagged commit (it may be missing).

- `0.0.1-alpha.N` closes milestone MN: the milestone whose title starts with `MN ` must exist once and have no open
  issue.
- `0.0.1-alpha.5` closes M2, M3, M4 and M5 together. Each must also be closed and be named in a row of the notes'
  `## Exit criteria` table whose state is `Done: <evidence>`.
- `0.0.1-alpha.2`, `0.0.1-alpha.3` and `0.0.1-alpha.4` are never made, nor any `0.0.1-alpha.2.K`, `0.0.1-alpha.3.K` or
  `0.0.1-alpha.4.K`.
- `0.0.1-alpha.5.K` needs the tag `v0.0.1-alpha.5`. Any other `0.0.1-alpha.N.K` passes, as does a `+dev` build.
- A release whose milestones read is not a list of milestones fails.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

RELEASE = re.compile(r"^0\.0\.1-alpha\.([1-9][0-9]*)(?:\.([1-9][0-9]*))?$")
# The one release that closes several milestones, each with its exit check in the notes.
TOGETHER, TOGETHER_CLOSES = 5, (2, 3, 4, 5)
NEVER = {2, 3, 4}
ROW = re.compile(r"^\|\s*(?P<what>[^|]*?)\s*\|\s*(?P<state>[^|]*?)\s*\|\s*$")


def exit_rows(notes: str | None) -> list[tuple[str, str]]:
    """The rows of the notes' `## Exit criteria` table: (criterion, state)."""
    if notes is None:
        return []
    rows, inside = [], False
    for line in notes.splitlines():
        if line.startswith("## "):
            inside = line.strip() == "## Exit criteria"
            continue
        found = ROW.match(line) if inside else None
        if found and not set(found["state"]) <= set("-: "):
            rows.append((found["what"], found["state"]))
    return rows[1:]  # the first row is the header


def milestone_problem(version: str, number: int, milestones: list[dict]) -> str | None:
    prefix = f"M{number} "
    named = [m for m in milestones if m["title"].startswith(prefix)]
    if len(named) != 1:
        return f"{version} closes milestone M{number}, but {len(named)} milestones have a title starting {prefix!r}"
    if named[0]["open_issues"]:
        return f"{version} closes milestone {named[0]['title']!r}, which still has {named[0]['open_issues']} open issues"
    return None


def evidence_problem(version: str, number: int, milestones: list[dict], rows: list[tuple[str, str]]) -> str | None:
    title = next(m["title"] for m in milestones if m["title"].startswith(f"M{number} "))
    if next(m["state"] for m in milestones if m["title"] == title) != "closed":
        return f"{version} closes milestone {title!r}, which is not closed"
    mine = [state for what, state in rows if re.search(rf"\bM{number}\b", what)]
    if not any(re.fullmatch(r"Done:\s*\S.*", state) for state in mine):
        return (
            f"{version} closes milestone {title!r}, but the release notes' Exit criteria have no row for M{number}"
            " whose state is 'Done: <evidence>'"
        )
    return None


def is_milestones(milestones: object, with_state: bool) -> bool:
    return isinstance(milestones, list) and all(
        isinstance(m, dict)
        and isinstance(m.get("title"), str)
        and isinstance(m.get("open_issues"), int)
        and (not with_state or m.get("state") in ("open", "closed"))
        for m in milestones
    )


def problem(version: str, milestones: object, tags: set[str], notes: str | None) -> str | None:
    """Why `version` may not be released now, or None."""
    found = RELEASE.match(version)
    if not found:
        return None
    n, k = int(found.group(1)), found.group(2)
    if not is_milestones(milestones, with_state=n == TOGETHER):
        return "the milestones read from GitHub are not a list of milestones"
    if n in NEVER:
        return f"{version}: there is no 0.0.1-alpha.{n} release; 0.0.1-alpha.5 closes M2, M3, M4 and M5 together"
    if k:
        if n == TOGETHER and "v0.0.1-alpha.5" not in tags:
            return f"{version} follows v0.0.1-alpha.5, which is not tagged"
        return None
    if n != TOGETHER:
        return milestone_problem(version, n, milestones)
    rows = exit_rows(notes)
    for number in TOGETHER_CLOSES:
        if reason := milestone_problem(version, number, milestones) or evidence_problem(
            version, number, milestones, rows
        ):
            return reason
    return None


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("version")
    parser.add_argument("--tags", type=Path, required=True)
    parser.add_argument("--notes", type=Path, required=True)
    args = parser.parse_args()
    try:
        milestones = json.load(sys.stdin)
        tags = set(args.tags.read_text().split())
    except (OSError, ValueError) as error:
        print(f"::error::could not read the milestones or the tags: {error}")
        return 1
    notes = args.notes.read_text() if args.notes.is_file() else None
    reason = problem(args.version, milestones, tags, notes)
    if reason:
        print(f"::error::{reason}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
