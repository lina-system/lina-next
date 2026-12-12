"""scripts/release/milestone_closed.py: which release tags docs/versioning.md allows."""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "release" / "milestone_closed.py"
sys.path.insert(0, str(SCRIPT.parent))

from milestone_closed import problem


def milestone(title: str, open_issues: int = 0, state: str = "closed") -> dict:
    return {"title": title, "open_issues": open_issues, "state": state}


def notes(*rows: str) -> str:
    table = "\n".join(f"| {row} |" for row in rows)
    return f"# LINA\n\n## Exit criteria\n\n| Criterion | State |\n| --- | --- |\n{table}\n\n## Install\n\n| M9 | Done: x |\n"


DONE = notes("M2 Conversation exit check | Done: run 1", "M3 Work that finishes exit check | Done: run 2",
             "M4 Memory exit check | Done: run 3", "M5 Always on exit check | Done: run 4",
             "CI green on the tagged commit | Open: checked on the tag")
TAGS = {"v0.0.1-alpha.1", "v0.0.1-alpha.1.1"}
TITLES = {2: "M2 Conversation", 3: "M3 Work that finishes", 4: "M4 Memory", 5: "M5 Always on (alpha.5)"}


def alpha5(changed: dict[int, dict] | None = None) -> list[dict]:
    found = {number: milestone(title) for number, title in TITLES.items()}
    found.update(changed or {})
    return [milestone("M1 One engine (alpha.1)"), *found.values(), milestone("M6 Life & World (alpha.6)", 8, "open")]


def test_alpha_5_passes_when_m2_to_m5_are_closed_empty_and_have_their_evidence() -> None:
    assert problem("0.0.1-alpha.5", alpha5(), TAGS, DONE) is None


def test_alpha_5_fails_while_any_of_m2_to_m5_is_not_done() -> None:
    for number, title in TITLES.items():
        assert "1 open issues" in problem("0.0.1-alpha.5", alpha5({number: milestone(title, 1)}), TAGS, DONE)
        assert "not closed" in problem("0.0.1-alpha.5", alpha5({number: milestone(title, 0, "open")}), TAGS, DONE)
        missing = [m for m in alpha5() if not m["title"].startswith(f"M{number} ")]
        assert "0 milestones" in problem("0.0.1-alpha.5", missing, TAGS, DONE)


def test_alpha_5_fails_without_done_evidence_for_each_milestone_even_with_no_open_issue() -> None:
    assert "no row for M2" in problem("0.0.1-alpha.5", alpha5(), TAGS, None)
    assert "no row for M2" in problem("0.0.1-alpha.5", alpha5(), TAGS, "# LINA 0.0.1-alpha.5\n")
    open_m3 = DONE.replace("| Done: run 2", "| Open: running")
    assert "no row for M3" in problem("0.0.1-alpha.5", alpha5(), TAGS, open_m3)
    bare_m4 = DONE.replace("| Done: run 3", "| Done:")
    assert "no row for M4" in problem("0.0.1-alpha.5", alpha5(), TAGS, bare_m4)
    without_m5 = DONE.replace("M5 Always on exit check | Done: run 4", "Always on exit check | Done: run 4")
    assert "no row for M5" in problem("0.0.1-alpha.5", alpha5(), TAGS, without_m5)
    # A row outside the Exit criteria table is no evidence.
    elsewhere = DONE.replace("M5 Always on exit check", "Something else") + "\n| M5 | Done: elsewhere |\n"
    assert "no row for M5" in problem("0.0.1-alpha.5", alpha5(), TAGS, elsewhere)


def test_titles_match_with_and_without_the_alpha_suffix_and_not_by_a_longer_number() -> None:
    suffixed = alpha5({2: milestone("M2 Conversation (alpha.2)"), 4: milestone("M4 Memory (alpha.4)")})
    assert problem("0.0.1-alpha.5", suffixed, TAGS, DONE) is None
    assert "0 milestones" in problem("0.0.1-alpha.12", alpha5(), TAGS, DONE)
    only_m12 = [milestone("M12 Later"), *(milestone(t) for n, t in TITLES.items() if n != 2)]
    assert "0 milestones" in problem("0.0.1-alpha.5", only_m12, TAGS, DONE)


def test_a_stage_is_found_by_its_title_never_by_the_milestone_number_github_gave_it() -> None:
    # GitHub numbers milestones in the order they were made: M6 Life & World is number 8 and M8 is number 7.
    found = [
        {"number": 7, "title": "M8 Desktop app and Hands (alpha.8)", "open_issues": 0, "state": "closed"},
        {"number": 8, "title": "M6 Life & World (alpha.6)", "open_issues": 3, "state": "open"},
        {"number": 15, "title": "Desktop app (combined into M8)", "open_issues": 0, "state": "closed"},
    ]
    assert problem("0.0.1-alpha.8", found, TAGS, None) is None
    assert "3 open issues" in problem("0.0.1-alpha.6", found, TAGS, None)
    assert "0 milestones" in problem("0.0.1-alpha.7", found, TAGS, None)


def test_alpha_2_3_and_4_are_never_released_in_any_form() -> None:
    every_tag = TAGS | {"v0.0.1-alpha.2", "v0.0.1-alpha.3", "v0.0.1-alpha.4"}
    for version in ("0.0.1-alpha.2", "0.0.1-alpha.3", "0.0.1-alpha.4", "0.0.1-alpha.2.1", "0.0.1-alpha.3.2",
                    "0.0.1-alpha.4.1"):
        assert "0.0.1-alpha.5 closes M2, M3, M4 and M5" in problem(version, alpha5(), every_tag, DONE)


def test_alpha_4_fails_even_when_m2_m3_and_m4_are_done_with_their_evidence() -> None:
    m5_open = alpha5({5: milestone(TITLES[5], 12, "open")})
    assert "no 0.0.1-alpha.4 release" in problem("0.0.1-alpha.4", m5_open, TAGS, DONE)


def test_alpha_5_k_needs_the_alpha_5_tag_so_it_cannot_come_first() -> None:
    assert "v0.0.1-alpha.5, which is not tagged" in problem("0.0.1-alpha.5.1", alpha5(), TAGS, DONE)
    assert problem("0.0.1-alpha.5.1", [], TAGS | {"v0.0.1-alpha.5"}, None) is None
    m2_open = alpha5({2: milestone("M2 Conversation", 5, "open")})
    assert problem("0.0.1-alpha.5.1", m2_open, TAGS | {"v0.0.1-alpha.5"}, None) is None


def old_rule(version: str, milestones: list[dict]) -> str | None:
    """The check before one release closed several milestones: alpha.N needs MN to exist once with no open issue."""
    found = re.match(r"^0\.0\.1-alpha\.([1-9][0-9]*)$", version)
    if not found:
        return None
    named = [m for m in milestones if m["title"].startswith(f"M{found.group(1)} ")]
    return None if len(named) == 1 and not named[0]["open_issues"] else "fails"


def test_every_release_outside_alpha_2_to_5_is_judged_as_before() -> None:
    sets = [
        [],
        [milestone("M1 One engine (alpha.1)")],
        [milestone("M1 One engine", 2, "open"), milestone("M12 Later")],
        [milestone("M6 Life & World", 0, "open"), milestone("M8 Desktop app and Hands", 3, "open")],
        [milestone("M6 Life & World (alpha.6)", 1, "open"), milestone("M6 duplicate")],
        [milestone("M10 Glasses", 0, "closed"), milestone("M1 One engine", 0, "open")],
        [milestone("M9 Mobile app (alpha.9)", 0, "open"), milestone("M7 Records", 2, "open")],
    ]
    versions = ["0.0.1-alpha.1", "0.0.1-alpha.6", "0.0.1-alpha.7", "0.0.1-alpha.8", "0.0.1-alpha.9"]
    versions += ["0.0.1-alpha.10", "0.0.1-alpha.11", "0.0.1-alpha.12"]
    versions += ["0.0.1-alpha.1.1", "0.0.1-alpha.1.2", "0.0.1-alpha.6.1", "0.0.1-alpha.10.3"]
    versions += ["0.0.1-alpha.1+dev.3.abc", "0.0.1-alpha.5+dev", "0.0.1-alpha.1.1+dev.2.abc"]
    for version in versions:
        for found in sets:
            # No tags and no notes: neither matters outside alpha.5.
            assert (problem(version, found, set(), None) is None) == (old_rule(version, found) is None), (version, found)


def test_a_bad_milestone_read_fails() -> None:
    for version in ("0.0.1-alpha.5", "0.0.1-alpha.6", "0.0.1-alpha.1", "0.0.1-alpha.1.2", "0.0.1-alpha.5.1"):
        for bad in ({"message": "Not Found"}, [{"title": "M5 Always on"}], "x"):
            assert "not a list of milestones" in problem(version, bad, TAGS | {"v0.0.1-alpha.5"}, DONE)
    # alpha.5 also needs each milestone's state, as it checks that each is closed.
    stateless = [{"title": t, "open_issues": 0} for t in TITLES.values()]
    assert "not a list of milestones" in problem("0.0.1-alpha.5", stateless, TAGS, DONE)


def test_builds_that_are_not_releases_pass() -> None:
    for version in ("0.0.1-alpha.1.1+dev.3.abc", "0.0.1-alpha.4+dev", "0.0.1-alpha.5+dev", "0.0.1-alpha.2+dev.1.abc"):
        assert problem(version, None, set(), None) is None


def run(tmp_path: Path, version: str, stdin: str, tags: str = "v0.0.1-alpha.1\n") -> subprocess.CompletedProcess:
    (tmp_path / "tags.txt").write_text(tags)
    (tmp_path / "notes.md").write_text(DONE)
    return subprocess.run(
        [sys.executable, str(SCRIPT), version, "--tags", str(tmp_path / "tags.txt"), "--notes", str(tmp_path / "notes.md")],
        input=stdin, capture_output=True, text=True, check=False,
    )


def test_the_command_fails_on_an_empty_or_broken_read_and_passes_a_good_one(tmp_path: Path) -> None:
    assert run(tmp_path, "0.0.1-alpha.5", "").returncode == 1
    assert run(tmp_path, "0.0.1-alpha.6", "").returncode == 1
    assert "could not read" in run(tmp_path, "0.0.1-alpha.5", "{not json").stdout
    assert run(tmp_path, "0.0.1-alpha.5", json.dumps(alpha5())).returncode == 0
    failed = run(tmp_path, "0.0.1-alpha.4", json.dumps(alpha5()))
    assert failed.returncode == 1 and failed.stdout.startswith("::error::")
