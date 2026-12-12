"""scripts/ci/check_domain_boundaries.py on small temporary trees: which crossings it reports and when it fails."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "ci" / "check_domain_boundaries.py"
MIGRATION = """
CREATE SCHEMA talk; CREATE SCHEMA goals;
CREATE TABLE talk.messages (id bigint);
CREATE TABLE goals.todos (id bigint);
CREATE FUNCTION talk.lowest(x int) RETURNS int LANGUAGE sql AS $$ SELECT x $$;
-- Rollback: DROP TABLE goals.todos;
"""


def tree(tmp_path: Path, files: dict[str, str], allowlist: str = "", migrations: dict[str, str] | None = None) -> Path:
    for rel, text in {**{f"services/store/migrations/{k}": v for k, v in (migrations or {"0001_a.sql": MIGRATION}).items()},
                      **files, ".github/domain-boundary-allowlist.txt": allowlist}.items():
        (tmp_path / rel).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / rel).write_text(text, encoding="utf-8")
    return tmp_path


def run(repo: Path, *args: str) -> tuple[int, str]:
    proc = subprocess.run([sys.executable, str(SCRIPT), "--repo", str(repo), *args],
                          capture_output=True, text=True, timeout=60, check=False)
    return proc.returncode, proc.stdout + proc.stderr


GOALS = "crates/lina-core/src/goals.rs"
TALK = "crates/lina-core/src/talk/run.rs"


def test_arrows_own_schema_tests_and_prose_pass(tmp_path: Path) -> None:
    repo = tree(tmp_path, {
        TALK: 'use crate::goals::{self, Todo};\nconst Q: &str = "SELECT id FROM talk.messages";\n',
        GOALS: (
            "// crate::talk::run is named only in this comment\n"
            'const DOC: &str = "see talk.messages in docs";\n'
            'const Q: &str = "SELECT id FROM goals.todos JOIN events USING (id)";\n'
            "#[cfg(test)]\nmod tests {\n    use crate::talk::run;\n"
            '    const Q: &str = "INSERT INTO talk.messages VALUES (1)";\n}\n'
        ),
        "crates/lina-core/src/goals/tests.rs": "use crate::talk;\n",
        "crates/lina-core/src/tools/open.rs": 'const Q: &str = "SELECT id FROM talk.messages";\n',
    })
    assert run(repo) == (0, "check_domain_boundaries: 0 known crossing(s), 0 new, 0 gone\n")


def test_reports_each_crossing_by_identity(tmp_path: Path) -> None:
    repo = tree(tmp_path, {GOALS: (
        "use crate::talk::{self, run::{Engine, Turn as T}};\n"
        "fn f() { crate::talk::admit(); }\n"
        "use crate /* owning module */ ::talk :: Said;\n"
        'const A: &str = "INSERT INTO talk.messages (id) SELECT talk.lowest(1)";\n'
        'const B: &str = r#"SELECT id FROM talk.messages"#;\n'
        'const C: &str = "UPDATE ONLY talk.messages SET id = 2";\n'
        'const D: &str = "TRUNCATE TABLE talk.messages";\n'
        'const E: &str = r#"SELECT 1 FROM "talk"."messages" JOIN "talk".lowest (1) ON true"#;\n'
        'const F: &str = "select 1 from TALK . Messages";\n'
    )})
    code, out = run(repo)
    assert code == 1
    assert [line for line in out.splitlines() if line.startswith("new")] == [f"new crossing: {GOALS} {rule}" for rule in (
        "call talk.lowest 2", "read talk.messages 3", "use crate::talk", "use crate::talk::Said",
        "use crate::talk::admit", "use crate::talk::run::Engine", "use crate::talk::run::Turn", "write talk.messages 3")]


def test_a_new_crossing_fails_even_when_an_old_one_goes_and_the_count_stays(tmp_path: Path) -> None:
    repo = tree(tmp_path, {GOALS: "use crate::talk::Said;\n"}, allowlist=f"{GOALS} use crate::talk::Turn\n")
    code, out = run(repo)
    assert code == 1
    assert f"new crossing: {GOALS} use crate::talk::Said" in out
    assert f"remove from .github/domain-boundary-allowlist.txt: {GOALS} use crate::talk::Turn" in out


def test_more_statements_on_a_listed_table_fail(tmp_path: Path) -> None:
    query = '"SELECT id FROM talk.messages"'
    repo = tree(tmp_path, {GOALS: f"const A: &str = {query};\nconst B: &str = {query};\n"},
                allowlist=f"{GOALS} read talk.messages\n")
    code, out = run(repo)
    assert code == 1 and "(allowlist has 1, code has 2)" in out


def test_a_removed_crossing_cannot_come_back(tmp_path: Path) -> None:
    listed = f"# debt\n{GOALS} use crate::talk::Turn\n{GOALS} write talk.messages 2  # since lina#1\n"
    repo = tree(tmp_path, {GOALS: 'use crate::talk::Turn;\nconst A: &str = "DELETE FROM talk.messages";\n'},
                allowlist=listed)
    code, out = run(repo)
    assert code == 1 and f"{GOALS} write talk.messages" in out

    assert run(repo, "--shrink")[0] == 0
    assert (repo / ".github/domain-boundary-allowlist.txt").read_text() == (
        f"# debt\n{GOALS} use crate::talk::Turn\n{GOALS} write talk.messages  # since lina#1\n")

    (repo / GOALS).write_text("const A: &str = \"DELETE FROM talk.messages\";\n")
    run(repo, "--shrink")
    (repo / GOALS).write_text('use crate::talk::Turn;\nconst A: &str = "DELETE FROM talk.messages";\n')
    code, out = run(repo)
    assert code == 1 and f"new crossing: {GOALS} use crate::talk::Turn" in out



def test_a_commented_write_replacing_a_listed_read_fails(tmp_path: Path) -> None:
    repo = tree(tmp_path, {GOALS: 'const Q: &str = "UPDATE /* done */ talk.messages -- note\\n SET id = 1";\n'},
                allowlist=f"{GOALS} read talk.messages\n")
    code, out = run(repo)
    assert code == 1
    assert f"new crossing: {GOALS} write talk.messages" in out
    assert f"remove from .github/domain-boundary-allowlist.txt: {GOALS} read talk.messages" in out


@pytest.mark.parametrize(("literal", "expected"), [
    ('"SELECT \'--\' FROM talk.messages"', ["read talk.messages"]),
    ('"SELECT \'/*\' FROM talk.messages, \'*/\'"', ["read talk.messages"]),
    ('"-- source rows\\nSELECT * FROM talk.messages"', ["read talk.messages"]),
    ('"-- source rows\\\n    SELECT 1"', []),
    ('"SELECT \'talk.messages\' FROM goals.todos"', []),
    ('"SELECT E\'it\\\\\'s\' FROM talk.messages"', ["read talk.messages"]),
    ('"TRUNCATE goals.todos, ONLY talk.messages"', ["write talk.messages"]),
    ('"DELETE FROM ONLY talk.messages"', ["write talk.messages"]),
    ('"COPY talk.messages (id) FROM STDIN"', ["write talk.messages"]),
    ('"COPY talk.messages TO STDOUT"', ["read talk.messages"]),
    ('"SELECT $$--$$ FROM talk.messages"', ["read talk.messages"]),
    ('"SELECT /* outer /* inner */ -- still inside outer */ * FROM talk.messages"', ["read talk.messages"]),
    ('"SELECT 1 /* outer /* inner */ FROM talk.messages */"', []),
    ('"SELECT $x$ talk.messages -- $x$ FROM goals.todos"', []),
])
def test_sql_values_comments_and_escapes_do_not_hide_or_invent_a_crossing(tmp_path: Path, literal: str,
                                                                          expected: list[str]) -> None:
    repo = tree(tmp_path, {GOALS: f"const Q: &str = {literal};\n"})
    assert crossings(run(repo)[1]) == [f"{GOALS} {line}" for line in expected]



def crossings(out: str) -> list[str]:
    return [line.removeprefix("new crossing: ") for line in out.splitlines() if line.startswith("new")]


@pytest.mark.parametrize(("migration", "query", "expected"), [
    ("ALTER TABLE talk.messages RENAME TO lines;", "SELECT 1 FROM talk.lines", ["read talk.lines"]),
    ('CREATE SCHEMA early; CREATE TABLE early.notes (id bigint); ALTER TABLE early.notes SET SCHEMA "talk";',
     "SELECT 1 FROM talk.notes", ["read talk.notes"]),
    ("SET LOCAL search_path TO talk, public; CREATE TABLE notes (id bigint);", "SELECT 1 FROM talk.notes",
     ["read talk.notes"]),
    ("CREATE FUNCTION goals.f() RETURNS void LANGUAGE plpgsql AS $b$ BEGIN CREATE TABLE talk.notes (id bigint); END $b$;",
     "INSERT INTO talk.notes VALUES (1)", ["write talk.notes"]),
    ("", "SELECT 1 FROM talk.notes", []),
])
def test_sql_names_any_object_a_migration_gave_a_domain_schema(tmp_path: Path, migration: str, query: str,
                                                                expected: list[str]) -> None:
    memory = "crates/lina-core/src/memory.rs"
    repo = tree(tmp_path, {memory: f'const Q: &str = "{query}";\n'},
                migrations={"0001_a.sql": MIGRATION, "0002_b.sql": migration})
    assert crossings(run(repo)[1]) == [f"{memory} {line}" for line in expected]


SCHEDULER = "crates/lina-core/src/scheduler/tick.rs"


def test_the_scheduler_calls_any_domain_and_owns_its_tables(tmp_path: Path) -> None:
    repo = tree(tmp_path, {
        SCHEDULER: (
            "use crate::talk::{self, Turn};\nuse crate::goals;\n"
            'const A: &str = "INSERT INTO public.fires (id) VALUES (1)";\n'
            'const B: &str = "UPDATE public.routines SET id = 2 FROM public.events";\n'
        ),
        "crates/lina-core/src/scheduler.rs": 'const C: &str = "SELECT id FROM public.routines";\n',
    })
    assert run(repo) == (0, "check_domain_boundaries: 0 known crossing(s), 0 new, 0 gone\n")


@pytest.mark.parametrize(("path", "code", "found"), [
    (SCHEDULER, 'const Q: &str = "SELECT id FROM talk.messages";', "read talk.messages"),
    ("crates/lina-core/src/scheduler.rs", 'const Q: &str = "DELETE FROM goals.todos";', "write goals.todos"),
    (GOALS, 'const Q: &str = "UPDATE public.routines SET id = 1";', "write public.routines"),
    (TALK, 'const Q: &str = "SELECT id FROM public.fires";', "read public.fires"),
    (GOALS, "use crate::talk::Turn;", "use crate::talk::Turn"),
])
def test_direct_access_across_the_scheduler_fails(tmp_path: Path, path: str, code: str, found: str) -> None:
    code_, out = run(tree(tmp_path, {path: code + "\n"}))
    assert code_ == 1 and f"new crossing: {path} {found}" in out, out


NODES = "crates/lina-core/src/nodes.rs"


def test_the_node_registry_calls_any_domain_and_alone_writes_its_tables(tmp_path: Path) -> None:
    repo = tree(tmp_path, {NODES: (
        "use crate::talk::{Notice, notice_add};\nuse crate::goals;\n"
        'const A: &str = "UPDATE public.nodes SET seen_at = now()";\n'
        'const B: &str = "INSERT INTO public.node_asks (id) VALUES (1)";\n'
    )})
    assert run(repo) == (0, "check_domain_boundaries: 0 known crossing(s), 0 new, 0 gone\n")


@pytest.mark.parametrize(("path", "code", "found"), [
    (NODES, 'const Q: &str = "SELECT 1 FROM goals.todos WHERE id = 1";', "read goals.todos"),
    (GOALS, 'const Q: &str = "UPDATE public.nodes SET id = 1";', "write public.nodes"),
    (TALK, 'const Q: &str = "SELECT id FROM public.node_asks";', "read public.node_asks"),
])
def test_direct_access_across_the_node_registry_fails(tmp_path: Path, path: str, code: str, found: str) -> None:
    code_, out = run(tree(tmp_path, {path: code + "\n"}))
    assert code_ == 1 and f"new crossing: {path} {found}" in out, out


def test_a_listed_read_of_the_registry_does_not_admit_a_write(tmp_path: Path) -> None:
    listed = f"{GOALS} read public.nodes\n"
    repo = tree(tmp_path, {GOALS: 'const Q: &str = "UPDATE public.nodes SET id = 1";\n'}, listed)
    code, out = run(repo)
    assert code == 1 and f"new crossing: {GOALS} write public.nodes" in out, out
