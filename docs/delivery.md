# Delivery

How a change reaches `dev` under GitHub required checks:

1. **Issue.** Include `## Summary`, observable `## Done when` boxes, `## Context` (`Depends on: #n` or `none`), and `Size: S|M|L` ([template repo](https://github.com/lina-system/.github/tree/main/ISSUE_TEMPLATE)).
2. **Start.** Only start an issue whose `Blocked by` dependencies are closed. Wait for chained dependencies to merge into `dev`.
3. **Labels & milestones.** Set milestone (`MN <name>`, `Upkeep (rolling)`, or `Later`), kind, and size at open ([versioning](versioning.md)). Urgent blockers carry `priority/1` with a one-line reason.
4. **Pull request.** One PR per issue into `dev` from `<type>/<issue>-<slug>`, body with `Closes #<n>`, checked `## Done when`, and `## Verification` (commands + real output). For a user-visible change, add `changelog.d/<issue>.md` with [one bullet per change](../changelog.d/README.md). Otherwise add `no-changelog`. Small one-line fixes/typos may carry `no-issue`.
5. **Parallel work.** Avoid concurrent edits on the same storage/wire/command contract; everything else runs in parallel.
6. **Required checks.** See [CI](ci.md#required-checks-on-dev-and-main) for the checks that `Lint` runs and the other required jobs. UI PRs (`ui` label) also run browser QA against `app/.agents/skills/verify-lina-app/`. Automated reviews follow `## Code Review Rules` in [AGENTS.md](../AGENTS.md).
7. **Merge.** Only merge when every required check and `dev` CI are green (`gh pr merge --merge` into the merge queue, never `--admin`). Never merge over red `dev` except via `dev-red-fix` (passing a check red on `dev` without adding reds) or explicit owner `dev-red-approved` label. Never push past intended red checks.
8. **Post-merge.** Unresolved P2/P3 findings either fix/decline in one small follow-up round or file a normal issue; never file bundle follow-up issues. If `dev` turns red, fix or revert immediately.
9. **Release.** Milestones close only when the owner approves the `alpha.N` tag that closes them (`alpha.5` closes M2, M3, M4 and M5; [versioning](versioning.md)).
