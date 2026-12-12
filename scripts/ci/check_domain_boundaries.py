#!/usr/bin/env python3
"""Fail when lina-core code crosses a core domain boundary that is not already listed as known debt.

    python3 scripts/ci/check_domain_boundaries.py            # check the working tree
    python3 scripts/ci/check_domain_boundaries.py --shrink   # drop allowlist entries the code no longer has

ARCHITECTURE.md (Core domains) gives each of talk, goals, memory, world and permissions its own code and schema,
and the arrows of its diagram the only directions one domain may use another. Two rules follow:

- use:   production code under crates/lina-core/src/<domain> names `crate::<other domain>` only along an arrow
         (talk -> goals, memory, world, permissions; goals -> memory, world, permissions; memory -> permissions;
         world -> permissions, since every risky call passes permissions first).
- read / write / call: an SQL string in a domain's production code names only its own schema's tables, views and
         functions, and `public`. Even along an arrow it goes through the owning domain's code.
- platform: a shared-platform module that left a domain (PLATFORM) is bound by no arrow and may call any domain's
         code, but it names no domain's tables, and only it names the `public` tables it owns (schema-qualified).

Where tables end up once every migration has run is held by a test on a migrated store, not here: only Postgres knows
which statements of a migration ran.

Each finding has an identity that survives line moves: the file, the rule and the target (a `crate::` path or a
schema-qualified object), and for SQL the number of string literals that name it. The allowlist holds
the debt that existed when the check began. The check fails on a finding the allowlist lacks or exceeds, so a new
crossing is caught even when an old one is removed in the same change, and on an allowlist entry the code no longer
has, so a crossing once removed cannot come back unnoticed.
"""

from __future__ import annotations

import argparse
import re
import sys
from collections import Counter
from pathlib import Path

DOMAINS = ("talk", "goals", "memory", "world", "permissions")
ARROWS = {
    "talk": {"goals", "memory", "world", "permissions"},
    "goals": {"memory", "world", "permissions"},
    "memory": {"permissions"},
    "world": {"permissions"},
    "permissions": set(),
}
# Shared-platform modules under crates/lina-core/src (ARCHITECTURE.md, core domain rules) and the `public` tables each
# owns. Only modules that hold their own tables are listed: this is table ownership, not new arrows.
PLATFORM = {
    "scheduler": {("public", "routines"), ("public", "fires")},
    "nodes": {("public", "nodes"), ("public", "node_asks")},
}
SRC = "crates/lina-core/src"
MIGRATIONS = "services/store/migrations"
ALLOWLIST = ".github/domain-boundary-allowlist.txt"
RULES = ("use", "read", "write", "call")

IDENT = r"[A-Za-z_][A-Za-z0-9_]*"
CHAR_LITERAL = re.compile(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'\n])'")
CFG_TEST = re.compile(r"#\[cfg\(test\)\]")
USE_CRATE = re.compile(r"\buse\s+crate\s*::")
CRATE_PATH = re.compile(rf"\bcrate\s*::\s*((?:{IDENT}\s*::\s*)*{IDENT})")
ESCAPES = {"n": "\n", "t": "\t", "r": "\r", "0": "\0"}
SQL_TOKEN = re.compile(r"""
    (?P<space>\s+|--[^\n]*)                 # blanks and line comments
  | (?P<value>[Ee]'(?:''|\\.|[^'\\])*'|'(?:''|[^'])*'|(?P<tag>\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$).*?(?P=tag))  # a value
  | (?P<quoted>"(?:""|[^"])*")                 # a quoted identifier
  | (?P<word>[A-Za-z_][A-Za-z0-9_$]*)
  | (?P<other>.)
""", re.S | re.X)
SQL_WORDS = {"select", "insert", "update", "delete", "merge", "truncate", "copy", "from", "join", "into", "returning", "with",
             "values", "where", "exists"}


def block_end(text: str, i: int) -> int:
    """Where the block comment opening at `i` ends: PostgreSQL nests them, so each `/*` needs its own `*/`."""
    depth = 0
    while i < len(text):
        if text.startswith("/*", i):
            depth, i = depth + 1, i + 2
        elif text.startswith("*/", i):
            depth, i = depth - 1, i + 2
            if not depth:
                return i
        else:
            i += 1
    return i


def sql_tokens(text: str) -> list[tuple[str, str]]:
    """(kind, text) of each SQL token, without blanks and comments; a word lower-cased, a quoted name unquoted."""
    out, i = [], 0
    while i < len(text):
        if text.startswith("/*", i):
            i = block_end(text, i)
            continue
        m = SQL_TOKEN.match(text, i)
        i, kind = m.end(), m.lastgroup
        if kind == "space":
            continue
        if kind == "word":
            out.append(("name", m[0].lower()))
        elif kind == "quoted":
            out.append(("name", m[0][1:-1].replace('""', '"')))
        else:
            out.append((kind, m[0]))
    return out


def copies_in(tokens: list[tuple[str, str]], k: int) -> bool:
    """Whether `COPY <table> [(columns)]` from token `k` on is `FROM`, which writes the table, or `TO`, which reads it."""
    if k < len(tokens) and tokens[k][1] == "(":
        while k < len(tokens) and tokens[k][1] != ")":
            k += 1
        k += 1
    return k < len(tokens) and tokens[k][1] == "from"


def sql_references(text: str, owner: str, objects: set[tuple[str, str]]) -> set[tuple[str, str]]:
    """(rule, schema.object) of each object of another domain the SQL names: written, called or read."""
    tokens = sql_tokens(text)
    if not any(kind == "name" and word in SQL_WORDS for kind, word in tokens):
        return set()
    found, truncating = set(), False
    for k, (kind, word) in enumerate(tokens):
        before = [w for _, w in tokens[max(0, k - 3):k]]
        if kind == "name" and word == "truncate":
            truncating = True
        elif truncating and not (kind == "name" or word in {",", "."}):
            truncating = False
        if kind != "name" or k + 2 >= len(tokens) or tokens[k + 1][1] != "." or tokens[k + 2][0] != "name":
            continue
        if k and tokens[k - 1][1] == ".":
            continue
        schema, name = word, tokens[k + 2][1]
        if schema == owner or (schema, name) not in objects:
            continue
        lead = [w for w in before if w != "only"][-2:]
        if lead[-1:] == ["copy"]:
            rule = "write" if copies_in(tokens, k + 3) else "read"
        elif truncating or lead[-1:] == ["update"] or lead in (["insert", "into"], ["merge", "into"], ["delete", "from"]):
            rule = "write"
        elif k + 3 < len(tokens) and tokens[k + 3][1] == "(":
            rule = "call"
        else:
            rule = "read"
        found.add((rule, f"{schema}.{name}"))
    return found


NAME = rf"(?:\"?{IDENT}\"?\s*\.\s*)?\"?{IDENT}\"?"
# Every way a migration gives a domain schema an object name. Function bodies, strings and conditional blocks are read
# too: a name that never existed only widens the inventory, and the inventory only tells SQL from prose.
NAMING = re.compile(
    rf"\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:UNLOGGED\s+)?(?:TABLE|VIEW|MATERIALIZED\s+VIEW|FUNCTION|PROCEDURE|SEQUENCE|"
    rf"TYPE|DOMAIN)\s+(?:IF\s+NOT\s+EXISTS\s+)?(?P<created>{NAME})"
    rf"|\bALTER\s+(?:TABLE|VIEW|MATERIALIZED\s+VIEW|FUNCTION|PROCEDURE|SEQUENCE|TYPE|DOMAIN)\s+(?:IF\s+EXISTS\s+)?"
    rf"(?:ONLY\s+)?(?P<altered>{NAME})\s*(?:\([^)]*\))?\s+"
    rf"(?:SET\s+SCHEMA\s+\"?(?P<schema>{IDENT})\"?|RENAME\s+TO\s+\"?(?P<renamed>{IDENT})\"?)"
    rf"|\bSET\s+(?:(?:SESSION|LOCAL)\s+)?search_path\s*(?:TO|=)\s*(?P<path>[^;$]+)",
    re.I,
)


def split_name(name: str) -> list[str]:
    return [part.strip().strip('"').lower() for part in name.split(".")]


def inventory(repo: Path) -> set[tuple[str, str]]:
    """Every (schema, name) a domain schema may have held after any migration: what tells an SQL reference such as
    `talk.messages` from prose such as `talk.md`. An unqualified name counts in every schema of the file's search
    paths, since the file may have set one before it."""
    objects: set[tuple[str, str]] = set()
    for path in sorted((repo / MIGRATIONS).glob("*.sql")):
        sql = path.read_text(encoding="utf-8")
        schemas = {"public"} | {part.strip(" '\"").lower() for m in NAMING.finditer(sql) if m["path"]
                                 for part in m["path"].split(",")}
        for m in NAMING.finditer(sql):
            if m["path"]:
                continue
            parts = split_name(m["created"] or m["altered"])
            homes = [parts[0]] if len(parts) == 2 else sorted(schemas)
            name = parts[-1]
            if m["schema"]:
                homes = [m["schema"].lower()]
            elif m["renamed"]:
                name = m["renamed"].lower()
            objects.update((home, name) for home in homes)
    return {o for o in objects if o[0] in DOMAINS}


def lex(src: str) -> tuple[str, list[tuple[int, str]]]:
    """Rust source with comments and string literals blanked (line breaks kept), and the string literals by offset."""
    code, literals, i, n = list(src), [], 0, len(src)

    def blank(start: int, end: int) -> None:
        for k in range(start, end):
            if code[k] != "\n":
                code[k] = " "

    while i < n:
        c = src[i]
        if src.startswith("//", i):
            end = src.find("\n", i)
            end = n if end == -1 else end
            blank(i, end)
            i = end
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif (m := re.compile(r'b?r(#*)"').match(src, i)) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            close = '"' + m[1]
            end = src.find(close, m.end())
            end = n if end == -1 else end
            literals.append((i, src[m.end():end]))
            blank(i, end + len(close))
            i = end + len(close)
        elif c == '"' or (c == "b" and src.startswith('b"', i) and (i == 0 or not src[i - 1].isalnum())):
            j, buf = i + (2 if c == "b" else 1), []
            while j < n and src[j] != '"':
                if src[j] == "\\" and j + 1 < n:
                    if src[j + 1] == "\n":  # a line continuation drops the break and the next line's indent
                        j += 2
                        while j < n and src[j] in " \t\n\r":
                            j += 1
                        continue
                    buf.append(ESCAPES.get(src[j + 1], src[j + 1]))
                    j += 2
                    continue
                buf.append(src[j])
                j += 1
            literals.append((i, "".join(buf)))
            blank(i, j + 1)
            i = j + 1
        elif c == "'" and (m := CHAR_LITERAL.match(src, i)):
            blank(i, m.end())
            i = m.end()
        else:
            i += 1
    return "".join(code), literals


def test_items(code: str) -> list[tuple[int, int]]:
    """Offsets of each `#[cfg(test)]` item: test code may reach across domains to set rows up."""
    spans = []
    for m in CFG_TEST.finditer(code):
        j = m.end()
        while True:
            while j < len(code) and code[j].isspace():
                j += 1
            if not code.startswith("#[", j):
                break
            j = code.index("]", j) + 1
        depth = 0
        while j < len(code):
            if code[j] == ";" and depth == 0:
                break
            if code[j] == "{":
                depth += 1
            elif code[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        spans.append((m.start(), j + 1))
    return spans


def expand_use(tree: str) -> list[str]:
    """`talk::{self, run::{Engine, Running}}` -> ['talk', 'talk::run::Engine', 'talk::run::Running']."""
    tree = re.sub(r"\s+", "", tree)
    brace = tree.find("{")
    if brace == -1:
        return [re.sub(r"::self$", "", tree)]
    prefix, body = tree[:brace], tree[brace + 1:tree.rindex("}")]
    items, depth, start = [], 0, 0
    for k, ch in enumerate(body):
        depth += ch == "{"
        depth -= ch == "}"
        if ch == "," and depth == 0:
            items.append(body[start:k])
            start = k + 1
    items.append(body[start:])
    out = []
    for item in filter(None, items):
        out += [prefix.rstrip(":") if sub == "self" else prefix + sub for sub in expand_use(item)]
    return out


def use_paths(code: str) -> list[tuple[int, str]]:
    """Every `crate::` path the code names, by offset: from `use` trees and written inline."""
    found, spans = [], []
    for m in USE_CRATE.finditer(code):
        end = code.index(";", m.end())
        tree = re.sub(r"\s+as\s+" + IDENT, "", code[m.end():end])
        found += [(m.start(), p) for p in expand_use(tree)]
        spans.append((m.start(), end))
    for m in CRATE_PATH.finditer(code):
        if not any(a <= m.start() < b for a, b in spans):
            found.append((m.start(), re.sub(r"\s+", "", m[1])))
    return found


def rust_findings(repo: Path, objects: set[tuple[str, str]]) -> Counter:
    found: Counter = Counter()
    root = repo / SRC
    owned = set().union(*PLATFORM.values())
    for path in sorted(root.rglob("*.rs")):
        rel_src = path.relative_to(root)
        owner = rel_src.parts[0].removesuffix(".rs")
        if (owner not in DOMAINS and owner not in PLATFORM) or path.name == "tests.rs" or "tests" in rel_src.parts[:-1]:
            continue
        foreign = objects | (owned - PLATFORM.get(owner, set()))
        rel = path.relative_to(repo).as_posix()
        code, literals = lex(path.read_text(encoding="utf-8"))
        tests = test_items(code)

        def in_test(offset: int) -> bool:
            return any(a <= offset < b for a, b in tests)

        for offset, target in use_paths(code):
            domain = target.split("::")[0]
            if owner in DOMAINS and domain in DOMAINS and domain != owner and domain not in ARROWS[owner] \
                    and not in_test(offset):
                found[(rel, "use", "crate::" + target)] = 1
        for offset, text in literals:
            if not in_test(offset):
                found.update({(rel, rule, target) for rule, target in sql_references(text, owner, foreign)})
    return found


def findings(repo: Path) -> Counter:
    return rust_findings(repo, inventory(repo))


def read_allowlist(path: Path) -> Counter:
    allowed: Counter = Counter()
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        fields = line.split("#", 1)[0].split()
        if not fields:
            continue
        if len(fields) not in (3, 4) or fields[1] not in RULES or (len(fields) == 4 and not fields[3].isdigit()):
            raise SystemExit(f"{path}:{number}: expected '<path> <{'|'.join(RULES)}> <target> [<count>]'")
        allowed[tuple(fields[:3])] += int(fields[3]) if len(fields) == 4 else 1
    return allowed


def entry(key: tuple[str, str, str], count: int) -> str:
    return " ".join(key) + (f" {count}" if count > 1 else "")


def shrink(path: Path, actual: Counter) -> None:
    """Lower or drop entries the code no longer has; never adds one."""
    kept = []
    for line in path.read_text(encoding="utf-8").splitlines():
        fields = line.split("#", 1)[0].split()
        if fields:
            key = tuple(fields[:3])
            count = min(int(fields[3]) if len(fields) == 4 else 1, actual.get(key, 0))
            if not count:
                continue
            note = line.partition("#")[2]
            line = entry(key, count) + (f"  #{note}" if note else "")
        kept.append(line)
    path.write_text("\n".join(kept) + "\n", encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[2])
    ap.add_argument("--shrink", action="store_true", help="drop allowlist entries the code no longer has")
    args = ap.parse_args()
    allowlist = args.repo / ALLOWLIST
    actual = findings(args.repo)
    if args.shrink:
        shrink(allowlist, actual)
    allowed = read_allowlist(allowlist)
    new = actual - allowed
    gone = allowed - actual
    for key, count in sorted(new.items()):
        print(f"new crossing: {entry(key, count)}"
              + (f" (allowlist has {allowed[key]}, code has {actual[key]})" if allowed[key] else ""))
    for key, count in sorted(gone.items()):
        print(f"gone from the code, remove from {ALLOWLIST}: {entry(key, count)}")
    if new:
        print("A domain may reach another only along ARCHITECTURE.md's arrows and only through that domain's code, "
              "never its tables. Call the owning domain's function instead.")
    if gone:
        print("Run `python3 scripts/ci/check_domain_boundaries.py --shrink`, so the removed crossing cannot return. "
              "A moved file is a new path: its entries move with it.")
    print(f"check_domain_boundaries: {sum(actual.values())} known crossing(s), {sum(new.values())} new, "
          f"{sum(gone.values())} gone")
    return 1 if new or gone else 0


if __name__ == "__main__":
    sys.exit(main())
