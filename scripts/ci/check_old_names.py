#!/usr/bin/env python3
"""Fail when a name that gave way to a name of ARCHITECTURE.md comes back.

    python3 scripts/ci/check_old_names.py [--root <checkout>]

The old names are the store names of services/store/renames.tsv and the rules below: the work machine program, the
header, the routes and API fields, the settings key, the module paths and engines other than lina-engine.
Migrations that already ran, the changelog, release notes, the frozen ARCHITECTURE and MANIFESTO and the map itself
keep the old names. A file that must name one (the one-time moves and their tests) is listed in ALLOWED with why.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path
from typing import NamedTuple

MAP = "services/store/renames.tsv"
MIGRATIONS = "services/store/migrations/"
# The last migration written with the old names. A later one is checked.
LAST_OLD_MIGRATION = 208
STORE_KINDS = {"table", "view", "sequence", "function", "type"}


class Rule(NamedTuple):
    kind: str
    pattern: re.Pattern[str]
    use: str
    # Path prefixes the rule does not read.
    skip: tuple[str, ...] = ()


RULES = [
    Rule("program", re.compile(r"lina-runner|lina_runner|LINA_RUNNER|runner_tools|runner_suite|serve/runner|(?i:\brunner protocol\b)"),
         "the program is lina-node (docs/core/nodes.md)"),
    Rule("worker", re.compile(r"lina-worker|lina_worker|LINA_WORKER|LINA Worker(?= \(| machines?\b| programs?\b| /)"),
         "a machine and its program are a node, lina-node; a LINA worker is a run in one of a node's slots"),
    Rule("header", re.compile(r"(?i)x-hermes-session-token"), "the header is X-Lina-Token"),
    Rule("route", re.compile(r"/api/lina/runner\b|/runner/(join|poll|runs|large-files)\b|/work/items\b|/work/settings\b|/api/lina/devices\b"),
         "the routes are /api/lina/node, /goals/items, /settings and /api/lina/nodes"),
    Rule("field", re.compile(r"\b(no_machine|MachinesView|RecordMachine|byMachine)\b"),
         "the API names a node: no_node, NodesView, RecordNode, byNode"),
    Rule("file", re.compile(r"\b(?:board|desk|goals|push|settings|talk|work)-client\.yaml\b|\bapi/nodes\.yaml\b|\bapi/runner\.yaml\b|\bcore/runner\.md\b|\bcore/work\.md\b|\bcore/brain\.md\b|\bwork-machines\.md\b"),
         "the files are api/{talk,goals,world,permissions,platform}.yaml, api/platform-node.yaml, core/nodes.md, core/goals.md and core/pages.md"),
    Rule("settings key", re.compile(r"devices\??\.workers\b"), "the settings key is devices.nodes"),
    Rule("module", re.compile(r"\b(crate|lina_core)::(work|brain|refine|policy|ask|keep|roster)\b"),
         "the module is under its domain: talk, goals, memory, world or permissions", ("engine/",)),
    Rule("engine", re.compile(r"(?i)\b(world|cognition|context|memory|brain|refine|refiner|goal|work|policy|dream) engine\b"
                              r"|(?i:\b(lachesis|clotho|atropos|moirai)\b)"),
         "the only engine is lina-engine; name the domain or the module", ("engine/",)),
    Rule("placeholder", re.compile(r"HERMES_SKILL_DIR|HERMES_SESSION_ID"),
         "a skill's placeholders are ${LINA_SKILL_DIR} and ${LINA_SESSION_ID}"),
    Rule("home", re.compile(r"\bHERMES_[A-Z]|\$\{?hermes_home\b|~/\.hermes\b|(?<![\w.])\.hermes/"),
         "the home is LINA_HOME (~/.lina)", ("engine/",)),
    Rule("agent folder", re.compile(r"\bprofiles/<|\bprofiles/\{|join\(\"profiles\"\)|\bprofile_roots\b|LINA_HOME/profiles\b"),
         "an agent's state is in LINA_HOME/agents/<agent>", ("engine/",)),
    Rule("events source", re.compile(r"VALUES \('work',|\bsource = 'work'|source === \"work\"|source: \"work\"|\"source\": \"work\""),
         "the goals domain's events carry source 'goals'"),
    Rule("tool field", re.compile(r"\b(invalid_runner|unknown_runner|NoRunner|MachineRunner)\b|machine-runner|of this runner\b|no runner of this name"),
         "a node's coding tool is a tool: the field tool, the list tools, invalid_tool and unknown_tool"),
    Rule("tier", re.compile(r"\btier-[23]\b"),
         "say proxy judgment for tier 2 and the approval floor for tier 3",
         ("engine/",)),
]
STORE_USE = "the store name is the one in the third column of " + MAP

# Paths no rule reads.
SKIPPED = re.compile(
    r"^(CHANGELOG\.md|.*/CHANGELOG\.md|changelog\.d/.*|docs/releases/.*|ARCHITECTURE[^/]*\.md|MANIFESTO[^/]*\.md|LICENSES/.*"
    r"|.*\.lock|.*lock\.json|.*\.generated\.ts|services/store/renames\.tsv"
    r"|scripts/ci/check_old_names\.py|tests/ci/test_check_old_names\.py)$"
)

# A file that names an old name on purpose: the kinds it may hold, and why.
ALLOWED = {
    # The node program moves the folder and the marker the earlier program wrote.
    "crates/lina-core/src/bin/lina-node/main.rs": {"program"},
    "crates/lina-core/src/bin/lina-node/skills.rs": {"program"},
    "crates/lina-core/tests/node_suite.rs": {"program"},
    "docs/core/nodes.md": {"program"},
    # The core refuses the earlier header.
    "crates/lina-core/tests/goals_suite/cors.rs": {"header"},
    # `migrate` moves its ledger from the old schema, and the tests write stores and reports of before the move.
    "crates/lina-core/src/main.rs": {"store"},
    "crates/lina-core/tests/memory_suite/migrate.rs": {"store", "settings key", "events source"},
    "crates/lina-core/tests/memory_suite/data_report.rs": {"store", "events source"},
    # The core moves each agent's folder once, and the notes say where it was.
    "crates/lina-core/src/world/folders.rs": {"agent folder"},
    "crates/lina-core/src/serve.rs": {"agent folder"},
    "docs/core/README.md": {"agent folder"},
    # The migration renames the events' source, and its test seeds the old one.
    "services/store/migrations/0212_events_source_goals.sql": {"events source"},
    # An applied migration names the node table where it was, and 0220 moves the platform tables to public.
    "services/store/migrations/0213_todo_default.sql": {"store"},
    "services/store/migrations/0220_platform_tables.sql": {"store"},
    # The upgrade notes name what an installed server still holds and what its clients still send.
    "docs/upgrade-domain-names.md": {"program", "settings key", "header", "route", "agent folder", "events source", "tool field",
                                      "placeholder", "home"},
}


def store_rule(root: Path) -> Rule | None:
    """The old store names of the map, as one pattern."""
    names = set()
    for line in (root / MAP).read_text(encoding="utf-8").splitlines():
        fields = line.split("\t")
        if len(fields) >= 3 and fields[0] in STORE_KINDS and fields[1] != fields[2]:
            names.add(re.escape(fields[1].split("(")[0]))
    if not names:
        return None
    return Rule("store", re.compile(r"(?<![\w.])(" + "|".join(sorted(names)) + r")\b"), STORE_USE)


def skipped(path: str) -> bool:
    if SKIPPED.match(path):
        return True
    if path.startswith(MIGRATIONS):
        number = path[len(MIGRATIONS):][:4]
        return number.isdigit() and int(number) <= LAST_OLD_MIGRATION
    return False


def check(root: Path) -> list[str]:
    tracked = [p for p in subprocess.run(
        ["git", "ls-files", "-z"], cwd=root, capture_output=True, text=True, encoding="utf-8", check=True
    ).stdout.split("\0") if p]
    rules = list(RULES)
    if (root / MAP).is_file():
        store = store_rule(root)
        if store:
            rules.append(store)
    errors = []
    for path in tracked:
        if skipped(path):
            continue
        file = root / path
        if file.is_symlink() or not file.is_file():
            continue
        try:
            text = file.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue
        allowed = ALLOWED.get(path, set())
        for number, line in enumerate(text.splitlines(), 1):
            for rule in rules:
                if rule.kind in allowed or path.startswith(rule.skip):
                    continue
                found = rule.pattern.search(line)
                if found:
                    errors.append(f"{path}:{number}: old {rule.kind} name {found.group(0)!r}: {rule.use}")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    errors = check(parser.parse_args().root)
    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        print(
            f"\n{len(errors)} old name(s). Use the new name. A file that must hold an old one (a one-time move or its "
            "test) goes in ALLOWED of scripts/ci/check_old_names.py with the reason.",
            file=sys.stderr,
        )
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
