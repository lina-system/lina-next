# LINA development guide

What every change in this repository needs and no check can hold. Read `engine/AGENTS.md` before
editing under `engine/`, and open the matching skill when your task touches its area:

- Issue to merged pull request: `.agents/skills/delivery/SKILL.md`
- PostgreSQL migrations and upgrades: `.agents/skills/store-migration/SKILL.md`
- OpenAPI schemas and generated app client types: `.agents/skills/api-contract/SKILL.md`
- Web app browser verification: `app/.agents/skills/verify-lina-app/SKILL.md`

**Never give up on the right solution.**

## Rules that apply everywhere

- **Before you call it a bug,** verify the claim and its intent (`git log -p -S "<symbol>"`).
  Isolation between agent scopes and domains is often the design, an absence can be load-bearing,
  and a fix must name the line where the bug manifests.
- **No defensive clutter:** no wrappers or `try/except: pass` around code that cannot fail, no
  unused flags, and no dead code without E2E proof. Comments keep the WHY and cut the WHAT.
- **Tests:** add one or two invariant tests per fix, proven red on the base. Assert observable
  behavior contracts, never change-detectors or source-reading assertions.
- **Rejected even when well-built:** outbound telemetry without an opt-in gate, third-party
  products in the core tree (ship them outside LINA, such as an MCP server), and fixes that
  destroy the feature they secure.
- **Forked code:** maintain external code independently for LINA without preserving upstream
  abstractions or chasing syncs; keep license rows and notices in sync (`docs/licenses.md`).
- **Security:** `SECURITY.md` defines scope. Report in-scope vulnerabilities privately via GitHub
  Security Advisories, never in public issues, PRs, commits, or comments. Public hardening must
  name the boundary that fails with a repro on `dev`.
- **Manifesto and architecture:** every change follows `MANIFESTO.md` and `ARCHITECTURE.md`
  (detailed specs in `docs/`). Keep `ARCHITECTURE.md` and `ARCHITECTURE.ko.md` in sync, track
  gaps as issues, and never write "not yet" in architecture docs. PR authors never add
  `manifesto-approved` or `architecture-approved`; each requires the owner's explicit approval.
- For a user-visible change, add `changelog.d/<issue>.md` ([format](changelog.d/README.md)).
  Only the release pull request edits `CHANGELOG.md`.
- **Commits and PRs:** merge `dev` into the branch before merging; PRs join `dev` as merge
  commits (`docs/delivery.md`).

## Code Review Rules

`docs/delivery.md`. P1 unless noted:
- The diff misses an item of the PR's `## Done when`.
- Behaviour changed outside the issue's scope (formatting and renames there: P2).
- A test disabled, skipped, or weakened.
