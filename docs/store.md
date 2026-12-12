# Core database

> Architecture: [Storage layout](../ARCHITECTURE.md#storage-layout)

All structured persistent state lives in PostgreSQL with `pgvector` under `services/store/` (Docker Compose project `lina-server`, service `db`, volume `lina-server-pgdata`, init script `services/store/initdb/10-lina-store.sh`). Applied migrations in `services/store/migrations/` are immutable.

## Schemas

One schema per domain of [ARCHITECTURE.md](../ARCHITECTURE.md), plus `public` for shared platform tables.

| Schema | Holds |
| --- | --- |
| `talk` | conversations, turns, `session_lines`, messages, message parts, tool calls, summaries, notices |
| `goals` | goals, tasks, runs, artifacts, the failed commits of a run's files (`commit_failures`), todos, decisions (the goal plan's own; approval decisions are in `permissions`), retros, reports and their versions |
| `memory` | raw sources and spans, `standing_rules`, Brain pages, aliases, lines, and line sources ([pages.md](core/pages.md)), embeddings (`qwen3-embedding-8b`, 1,024 dims) and chunks, external channel intake (`channel_*`), people and their links, and the search function |
| `world` | agents, the owner, tastes |
| `permissions` | call grants, decisions, pairings, secret store connections and uses |
| `public` | shared core tables: `schema_migrations`, `events`, `model_calls`, `settings`, web push (`push_subscriptions`, `pushes`), the scheduler (`routines`, `fires`) and the node registry (`nodes`, `node_asks`); migration `0220` moved the last four out of `goals` |

- [`services/store/renames.tsv`](../services/store/renames.tsv) maps every object name before migration `0206` to its current name (tables, views, sequences, functions, domain types, indexes). `data report --before` reads it to match old reports against renamed tables.

## Roles and row-level security

| Role | Used by | Access |
| --- | --- | --- |
| `lina` | `lina-core migrate`, `storage backup`, `keep`, `PATCH /agents/{agent}` | cluster superuser (`LINA_STORE_OWNER_DSN`) |
| `lina_app` | `lina-core serve`, `storage check` (`LINA_STORE_DSN`) | scoped to `lina.agent_id` via `lina_agent_rows` / `public.lina_apply_agent_rls`; shared reads on `scope = 'agents'` and `*` rows; restrictive person/group `holder` check via `public.lina_current_holders()`; `talk.stored_files()` gives the removal pass and `storage check` the distinct large-file pointers (sha256, size) of every agent's messages and nothing else of a message, not the message or its agent; any agent's scope may call it |

- Agent-scoped queries run inside `Store::scoped` (`SET LOCAL lina.agent_id`). Shared goal and dispatch queries run inside `Store::shared`, where RLS hides agent-private rows.
- `memory.standing_rules` enforces immutability and tombstone erasure via triggers and `memory.record_standing_rule(...)`; writes require an owner conversation source turn.

## Migrations

`lina-core migrate` connects with `LINA_STORE_OWNER_DSN` and applies pending `NNNN_<name>.sql` files from `services/store/migrations/` inside individual transactions recorded in `public.schema_migrations`.

- Never edit or delete an already applied migration.
- Never add destructive `DROP`, `DELETE`, or `TRUNCATE` statements (`scripts/ci/check_migration_data.py`). Reviewed drops must be listed in `REVIEWED_DROPS` in that script; `CASCADE`, `DELETE`, and `TRUNCATE` remain rejected.
- Migration `0206` moves tables to domain schemas and drops the old schemas (`brain`, `channel`, `reports`, `roster`, `vec`, `work`) once empty. `lina-core migrate` moves `schema_migrations` from `memory` to `public` once before reading it.
- Migrations `0002`, `0003`, and `0015` grant to `honcho` (dropped by `0204`), and `0016` creates `lina_refiner` (dropped by `0205`). Because PostgreSQL roles are cluster-wide, `lina-core migrate` creates `honcho` without login on fresh stores before `0002`, and `0204`/`0205` drop each role once no other database in the cluster holds grants to it.
- New migrations must take the next number above `dev` before merging (`scripts/ci/check_migration_numbers.py`). Out-of-order files below the highest applied version are refused.

## Backups and integrity checks

```sh
lina-core storage backup <folder> --forge <git url with {repo}> [--store-container <name>]
lina-core storage check --forge <git url with {repo}>
lina-core data report <file> [--before <report>]
```

- `data report` inspects all user tables inside one read-only snapshot transaction (`LINA_STORE_OWNER_DSN`), recording column lists, row counts, and order-independent MD5 row digests. With `--before`, it exits `0` only on `"only additions"` and `1` if any row changed or vanished. Two kinds of rows a migration writes again in place count as `rewritten by a migration`: a table `services/store/renames.tsv` marks `rows`, when the report was taken before it moved; and a column a migration of `IN_PLACE` in `crates/lina-core/src/data_report.rs` sets from one value to another (`0212`, `public.events.source`), only when that migration ran after the report and only for the rows its transaction wrote (their `xmin` is its ledger row's), which must hold the new value and, with the old one put back, give the report's count and digest.
- `storage backup` writes `db.dump` (`pg_dump`, or the store container's with `--store-container`) and Forge bundles under `<folder>/<UTC date>/`. `storage check` verifies DB, Forge refs/blobs, and large-file S3 objects after restore.
- Restoring a dump taken before migration `0204` or `0205` into a fresh cluster requires `CREATE ROLE honcho NOLOGIN` (pre-`0204`) or `CREATE ROLE lina_refiner NOLOGIN` (pre-`0205`) first; `lina-core migrate` drops them afterward.
