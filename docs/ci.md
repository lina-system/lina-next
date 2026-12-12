# CI

GitHub Actions workflows live in `.github/workflows/`.

- `ci.yml` ("CI"): runs on pull requests into `dev` and `main`, merge-queue entries (`merge_group`), pushes to `dev`, and `workflow_dispatch`. The first job (`detect`) runs `scripts/ci/classify_changes.py` so unaffected lanes skip cleanly (plain Markdown docs and `changelog.d/` changes skip Rust, engine, and contract lanes, except `docs/core/engine.md` and `docs/api/*.yaml`; wide fan-out triggers on `.github/workflows/ci.yml` and `.github/actions/`), and `scripts/ci/queue_tested.py` so a merge-queue entry skips jobs that already passed on an identical pull-request tree.
- `app-native.yml` ("App native"): checks the `app/native/` workspace skeleton on macOS.
- `cargo-deny.yml` ("Rust dependency policy"): checks `deny.toml` bans and sources on pull requests touching Cargo manifests, lockfiles, `deny.toml`, or the workflow, and checks advisories daily or on lockfile changes.
- `codeql-swift.yml` ("Swift static analysis"): static Swift analysis for `helper/macos/` (non-required).
- `codex-review-gate.yml` ("Merge gates") and `merge-gate-signal.yml` ("Merge gate signal"): set the `Automated review`, `Linked issue`, `dev green`, and `Manifesto freeze` commit statuses via `scripts/ci/codex_review_gate.py`.
- `ui-qa.yml` ("UI QA"): runs browser QA against `app/.agents/skills/verify-lina-app/` on `ui`-labelled pull requests.

## Required checks on `dev` and `main`

Skipped checks count as passed so unrelated diffs do not block. The ruleset requires these 23 checks by exact name.

| Check | Source | Green when |
| --- | --- | --- |
| **Lint** | `ci.yml` | `check_migration_numbers.py`, `check_migration_data.py`, `check_domain_boundaries.py` (known crossings in `.github/domain-boundary-allowlist.txt`; [Domain boundaries](#domain-boundaries)), `check_release_migrations.py`, `check_agent_text.sh`, `check_arch_doc_links.py`, `check_ported_notices.py`, `check_skill_homes.py`, `check_old_names.py`, `check_anti_slop.py`, `check_action_pins.sh`, `check_core_loop_stays_deleted.sh`, `check_changelog.py` (edits to `CHANGELOG.md` require a change to `[workspace.package] version` in `Cargo.toml`), `check_blob_size.py` (500 KiB cap; exceptions in `.github/blob-size-allowlist.txt`), `check_rust_toolchain_pin.sh`, the supply-chain diff audit, `ruff check .`, and `check-clean-worktree` (blocking) pass. |
| **Rust tests (Linux)** | `ci.yml` | `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test --workspace` via `scripts/ci/cargo_test_parallel.py --jobs 1` (fails on any `#[ignore]`). |
| **Rust tests (macOS)** | `ci.yml` | `cargo test --locked --package lina-core` on macOS (Homebrew Postgres with pgvector, no locale) when `helper/`, macOS paths, or `rust-toolchain.toml` change, on `dev-red-fix`, or on `dev` push. |
| **CI script tests** | `ci.yml` | `pytest tests/ci` passes when `tests/ci/`, `scripts/ci/`, or `.github/` change. |
| **Library script tests** | `ci.yml` | `check_library_tests.py` passes, and `node --test`, `bun test`, and `statechart` (with pinned TLC and Lean) pass when `library/`, `scripts/ci/check_library_tests.py`, `ci.yml`, or `.github/actions/` change. |
| **LINA Helper (macOS)** | `ci.yml` | Swift tests, `unlock` native checks, and helper app build pass when `helper/`, `ci.yml`, or `.github/actions/` change. |
| **App (build, test and capture)** | `ci.yml` | In `app/`: `check:personal`, `npm run generate` (clean git diff on `src/api`), `npm test`, `npm run build`, and Playwright captures pass. |
| **Engine contract** | `ci.yml` | `cargo_test_parallel.py --jobs 1 --package lina-core --features engine` passes `engine_talk` against a built `lina-engine`. |
| **Engine contract (goal)** | `ci.yml` | `cargo_test_parallel.py --jobs 1 --package lina-core --features engine` passes `engine_contract`, `contract`, `engine_api`, `goal_suite`, `todo_suite`, and `voice` against a built `lina-engine`. |
| **Engine checks** | `ci.yml` | `bun lina/checks/provider-login.ts` and `bun run check:ts` pass when `engine/`, `crates/lina-mock-magpie/`, `ci.yml`, or `.github/actions/` change. |
| **Engine add-on and binary (linux-x64)** | `ci.yml` | Native add-on and `lina-engine` build and `--version` check pass on `ubuntu-24.04` when the `engine` lane is on (also warms the `dev` cache on `dev` push). |
| **Engine add-on and binary (linux-arm64)** | `ci.yml` | Same on `ubuntu-24.04-arm`. |
| **Engine add-on and binary (darwin-arm64)** | `ci.yml` | Same on `macos-15`. |
| **Engine tests (lina)** | `ci.yml` | `bun test lina/test` passes against `lina-mock-magpie` when the `engine` lane is on. |
| **Engine tests (workspace)** | `ci.yml` | `bun run ci:test:ts:workspace` passes when the `engine` lane is on. |
| **Engine tests (native packages)** | `ci.yml` | `bun run ci:test:ts:native` passes when the `engine` lane is on. |
| **Engine tests (coding-agent singleton)** | `ci.yml` | `bun run ci:test:coding-agent:singleton` passes when the `engine` lane is on. |
| **Engine tests (coding-agent runtime)** | `ci.yml` | `bun run ci:test:coding-agent:runtime` passes when the `engine` lane is on. |
| **Engine tests (coding-agent native)** | `ci.yml` | `bun run ci:test:coding-agent:native` passes when the `engine` lane is on. |
| **Automated review** | `codex-review-gate.yml` | No unresolved P0 or P1 automated review findings on the current head. |
| **Linked issue** | `codex-review-gate.yml` | Pull request body closes an open issue in this repository or carries the `no-issue` label. |
| **dev green** | `codex-review-gate.yml` | Latest `dev` push CI run passed, or the pull request carries `dev-red-fix` (fixing dev's red without adding new failures) or `dev-red-approved`. |
| **Manifesto freeze** | `codex-review-gate.yml` | `MANIFESTO*.md` is untouched or the pull request carries `manifesto-approved`, and `ARCHITECTURE*.md` is untouched or the pull request carries `architecture-approved`. As with `dev-red-approved`, a label counts only when a repository admin added it last. |

## Merge queue and `dev` push split

The `dev` merge queue verifies every merge commit before it lands on `dev`, so `ci.yml` splits work across events instead of running the same jobs twice.

- **Pull request and `merge_group`:** run `Lint`, `Rust tests (Linux)`, `Engine contract`, `Engine contract (goal)`, `Engine checks`, the three `Engine add-on and binary` targets, the six `Engine tests` buckets, `CI script tests`, `Library script tests`, `LINA Helper (macOS)`, `App (build, test and capture)`, `App glasses lens (simulator)`, and `Rust tests (macOS)` on macOS-specific changes. In `merge_group`, `scripts/ci/queue_tested.py` skips any lane job that already passed on an identical pull-request tree.
- **Push to `dev`:** skips the merge-queue jobs above and runs post-merge verification and release builds only: `Rust tests (macOS)`, `Rust tests (Linux arm64)`, `Linux binaries (x64)`, `Linux binaries (arm64)`, the three `Engine add-on and binary` targets when the `engine` lane changed (warming the `dev` add-on cache), and `Test image cache (x64)`. A pull request with the `dev-red-fix` label also runs these post-merge jobs so a fix proves itself before merging.
- **`workflow_dispatch`:** runs every job as a full manual sweep.

## The tests' Postgres image

`Rust tests (Linux)`, `Rust tests (Linux arm64)`, `Engine contract` and `Engine contract (goal)` start Postgres from the pinned `pgvector/pgvector` image of `services/store/compose.yaml`. Before their tests, `.github/actions/test-image` (`scripts/ci/test_image.py`) loads it from the Actions cache, keyed by OS, architecture and the pinned digest, and keeps it only when its id is the one recorded when it was pulled by that digest. On a miss it pulls the image by its digest, up to five times with 15, 30, 60 and 120 seconds between attempts, each failure a warning that names the pull, and checks the digest. It names the image `lina-test-postgres:<digest>` in `LINA_TEST_IMAGE`, which the tests' `support` module runs instead of pulling. A push to `dev` saves the image to `dev`'s cache (`Test image cache (x64)`, and `Rust tests (Linux arm64)` for arm64), which pull requests and queue entries read.

## Runners and toolchain

- Every workflow runs on GitHub-hosted runners only (`ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-latest`, and `macos-15`).
- Rust toolchains are pinned per workspace: `rust-toolchain.toml` (`1.100.1`) for the core workspace, `engine/rust-toolchain.toml` (`nightly-2026-11-08`) for the engine, and `app/native/rust-toolchain.toml` (`1.99.1`) for the native app skeleton. `check_rust_toolchain_pin.sh` fails if a workflow or script overrides the toolchain with `cargo +...`, `rustup toolchain install <version>`, or `RUSTUP_TOOLCHAIN=...`.
- Release notes and public text check: `node app/scripts/check-personal-data.ts --files README.md CHANGELOG.md`.
- Release archives in `release.yml`: `lina-server-<version>-linux-x86_64.tar.gz` and `lina-server-<version>-linux-arm64.tar.gz` (`lina-core`, `lina-node`, `lina-telegram`, `lina-engine`, `install.sh`, `lina-server.service`, `app/`, `skills/`, `store/`, `licenses/`, laid out by `scripts/release/pack_server.sh`) and `lina-engine-<version>-macos-arm64.tar.gz` (`lina-engine`, `licenses/`), plus `SHA256SUMS` and build provenance attestations.
- `Install (linux-x86_64)` and `Install (linux-arm64)` in `release.yml` are not among the required checks. Each runs `scripts/release/check_install.sh` on the archives that run built: the install command on a clean machine, a first answered message, and a second run that changes nothing. The release page needs both. A pull request that changes `services/server/`, the store's `compose.yaml` or `initdb/`, or `scripts/release/` runs the Release workflow.

## Domain boundaries

`scripts/ci/check_domain_boundaries.py` holds the core domain rules of [ARCHITECTURE.md](../ARCHITECTURE.md#core-domains) in `lina-core`:

- **Directions.** Production code under `crates/lina-core/src/<domain>` names another domain (`crate::<domain>::…`) only along an arrow: `talk` uses `goals`, `memory`, `world` and `permissions`; `goals` uses `memory`, `world` and `permissions`; `memory` and `world` use `permissions`. `world → permissions` has no arrow in the diagram; it is allowed because every risky call passes `permissions` first.
- **Schemas.** An SQL string in a domain's production code names tables, views and functions of its own schema and `public` only, also along an arrow, and the check tells reads, writes and function calls apart.
- **Platform modules.** A shared-platform module that holds its own tables (`PLATFORM` in the script: `crates/lina-core/src/scheduler`, owning `public.routines` and `public.fires`, and the node registry `crates/lina-core/src/nodes.rs`, owning `public.nodes` and `public.node_asks`) is bound by no arrow and calls any domain's code, but its SQL names no domain's tables, and no other module's SQL names its tables. It adds no directions for platform code.
- **Table placement.** Not in this script: `memory_suite::migrate` runs every migration on a real store and requires the event stream, model ledger, settings, push, scheduler and node tables in `public`. Only Postgres knows which statements of a migration ran.

A crossing is known by its file, its rule and its target (a `crate::` path or a schema-qualified object), and an SQL crossing also by how many string literals name it, so moving lines changes nothing. `.github/domain-boundary-allowlist.txt` lists the crossings that were already there. The check fails on a crossing the list lacks or exceeds, even when another one is removed in the same change, and on a listed crossing the code no longer has: `--shrink` drops it, so a removed crossing cannot come back. A moved file is a new path, and its lines move with it.

Not checked, and why:

- Code outside the five domain modules (`tools`, `serve`, `wire`, `forge`, `voice` and the rest) names domain tables directly. ARCHITECTURE.md gives these modules no direction yet.
- Database function bodies. A function moved with `ALTER FUNCTION … SET SCHEMA` keeps its old text, so only a migrated database holds its final body.
- Whether a migration statement ran. SQL strings are matched against everything a migration creates, renames or moves into a domain schema, read from the migration text whether or not it ran. A name that never existed only widens that list; the list only tells SQL from prose such as `talk.md`.
- SQL assembled at run time, and test code (`#[cfg(test)]` items, `tests.rs`, `tests/` folders). The core sets no `search_path`, so its SQL names every schema.
- A domain that reaches another through a module outside the domains that re-exports it.

## Anti-slop lint rules

`scripts/ci/check_anti_slop.py` scans TypeScript tests (`app/src/**/*.test.{ts,tsx}`, `app/tests/**/*.test.{ts,tsx}`, `engine/lina/test/**/*.test.{ts,tsx}`), TypeScript product code (`app/src/**/*.{ts,tsx}` excluding `app/src/api/` and `app/src/kit/`, and `engine/lina/**/*.{ts,tsx}` excluding `engine/lina/test/`), and Rust sources (`crates/**/*.rs`) in the `Lint` job.

- **Two-tier severity:** use `error` only for patterns with zero honest counter-examples (focused `.only` tests, snapshot assertions, `#[ignore]` in Rust); use `warn` for judgment calls (`sleep-in-test`, `unannotated-skip`, `broad-module-mock`, `empty-catch`, `unsafe-any-cast`). Pass `--strict` locally to fail on warnings as well.
- **Adding a rule:** when a recurring PR review finding warrants automation, add a typed `Rule` entry to `RULES` in `scripts/ci/check_anti_slop.py` and add paired positive (must-catch) and negative (must-allow) fixtures to `RULE_FIXTURES` in `tests/ci/test_check_anti_slop.py`. `pytest tests/ci` enforces that every rule ID in `RULES` carries both fixture kinds.
