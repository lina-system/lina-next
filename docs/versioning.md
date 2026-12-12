# Versioning

LINA starts its version at `0.0.1`. The core and its
binaries and the app carry one version. The engine (`engine/`) is maintained directly as part of LINA
([docs/core/engine.md](core/engine.md)); a release archive names it by the release version.

## Alpha versions

The base `0.0.1` stays for the whole alpha. The pre-release part counts milestones:

- `0.0.1-alpha.N`: milestone N is closed. A milestone's title starts with `MN ` (`M2 Conversation`): the stage in the
  title counts, never the number GitHub gives the milestone. `0.0.1-alpha.1` closes M0 and M1. The next after it is
  `0.0.1-alpha.5`, which closes M2, M3, M4 and M5 together: there is no `0.0.1-alpha.2`, `0.0.1-alpha.3` or
  `0.0.1-alpha.4`. M2 to M5 stay separate milestones, each with its own exit check. From M6 on, `0.0.1-alpha.N` closes
  MN: `0.0.1-alpha.6` (M6 Life & World), `0.0.1-alpha.7` (M7 Records), `0.0.1-alpha.8` (M8 Desktop app and Hands),
  `0.0.1-alpha.9` (M9 Mobile app) and `0.0.1-alpha.10` (M10 Glasses).
- `0.0.1-alpha.N.K`: the K-th release after `0.0.1-alpha.N`, before the next milestone release (K = 1, 2, 3, ...). A fix
  release `0.0.1-alpha.1.K` stays possible before `0.0.1-alpha.5`; like every release, only the owner's approval and a
  pushed tag make one.

Semantic Versioning orders them `0.0.1-alpha.1` < `0.0.1-alpha.1.1` < `0.0.1-alpha.1.2` < `0.0.1-alpha.5`, because
numeric identifiers compare as numbers and a longer list of equal identifiers sorts later. Two forms are not used:

- A word after a hyphen (`0.0.1-alpha.1-hotfix.1`): `1-hotfix` compares as text and sorts above `alpha.5`.
- Build metadata as the counter (`0.0.1-alpha.1+1`): Semantic Versioning ignores build metadata when it orders.

The Release workflow fails a tag (`scripts/release/milestone_closed.py`):

- `v0.0.1-alpha.N` while the milestone whose title starts with `MN ` is missing or has open issues.
- `v0.0.1-alpha.5` unless each of M2, M3, M4 and M5 exists once, is closed, has no open issue, and is named in a row of
  the `## Exit criteria` table of `docs/releases/0.0.1-alpha.5.md` whose state is `Done: <evidence>`. A milestone with no
  open issue but no such row fails.
- `v0.0.1-alpha.2`, `v0.0.1-alpha.3`, `v0.0.1-alpha.4` and any `v0.0.1-alpha.2.K`, `v0.0.1-alpha.3.K` or
  `v0.0.1-alpha.4.K`, always.
- `v0.0.1-alpha.5.K` while `v0.0.1-alpha.5` is not tagged.
- Any release tag when the milestones cannot be read or are not a list of milestones.

The owner decides when the alpha ends and what version follows it.

## Builds that are not releases

A build from a release tag's own commit reports the release version. Any other build reports the last release tag
with build metadata: `0.0.1-alpha.N.K+dev.<commits since the tag>.<commit>`, as `git describe` counts them, so it never
claims a release number and never sorts above the next release. A checkout with no release tag reports
`<version>+dev.<commit>`, and a build without Git `<version>+dev`. `-dev` as a pre-release word is not used: `2-dev`
compares as text and sorts above `2`.

## Where the version lives

| Place | What it holds |
| --- | --- |
| `Cargo.toml` `[workspace.package] version` | The release version; every crate takes it with `version.workspace = true` |
| `app/package.json` `version` (and `app/package-lock.json`) | The same release version; the app build fails when the two differ |
| Git tag | `v` + the release version, on the commit that release is built from |
| `CHANGELOG.md` heading | `## [<version>] - <date>` |

What reports it, with the rule above for builds that are not releases:

- `lina-core --version`, `lina-node --version` and `lina-telegram --version` (`crates/lina-core/build.rs`).
- `GET /api/lina/status/checks`, field `core_version` (`docs/api/platform.yaml`).
- The app's settings screen, group 버전: the app's own version and the core's (`app/scripts/version.ts`).

## Making a release

1. Run `python3 scripts/release/fold_changelog.py` from the repository root on the release branch.
   It groups the [fragments](../changelog.d/README.md) by heading in issue number order under `## [Unreleased]`
   in `CHANGELOG.md` and removes the fragment files. Insert `## [<version>] - <date>` between `## [Unreleased]`
   and the new entries. In the same pull request to `dev`, update the version in `Cargo.toml`, `Cargo.lock`,
   `app/package.json` and `app/package-lock.json`.
2. After that pull request is merged with the required checks green, run the pre-release upgrade-safety audit
   ([.agents/skills/release-upgrade-safety/SKILL.md](../.agents/skills/release-upgrade-safety/SKILL.md)) on that `dev` commit
   and fast-forward `main` to it.
3. Tag the commit `v<version>` and push the tag. The release workflow builds the archives from the tag and makes the
   release page. Tags are never moved or deleted.

`0.0.1-alpha.N` gets a full release page with notes. Those of `0.0.1-alpha.5` have a row in `## Exit criteria` for each
of M2, M3, M4 and M5 with the state `Done: <evidence>`: where its exit check ran and what it showed. `0.0.1-alpha.N.K` gets
its tag, a changelog section and a short release page. Every release needs the owner's approval.
