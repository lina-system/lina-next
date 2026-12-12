# Nodes and worker runs (`lina-node`)

> Architecture: [Nodes and workers](../../ARCHITECTURE.md#nodes-and-workers)

A **node** is a work machine running the `lina-node` daemon (`crates/lina-core/src/bin/lina-node/`). A **worker** is an ephemeral task run executed on a node, not a machine or separate binary ([ARCHITECTURE.md](../../ARCHITECTURE.md#nodes-and-workers)). Nodes always initiate connections outbound to `lina-core` under `/api/lina/node` ([docs/api/platform-node.yaml](../api/platform-node.yaml)), authenticating with `Authorization: Bearer <token>` (SHA-256 hashed node token).

> **Current implementation vs ARCHITECTURE.** Today, worker runs on `lina-node` execute external coding tools (`claude`, `codex`, `cursor`, `antigravity`) and GPU tools (`transcribe`) directly on the host rather than `lina-engine` worker bundles inside isolated container slots with an outbound network gate. Migrating worker runs to `lina-engine` bundles and container slots is tracked in #163 and #111.

## Joining and polling

1. Create a 10-minute single-use invite code, in either of two ways. Both mint the code and open the invite through the same function, and both keep the node under an agent.
   - The nodes screen's join button calls `POST /api/lina/nodes/invites` with `{"name": "<name>"}` and shows `lina-node join <app origin> <code>` for the person to run on the work machine. Only the owner's device may call it (`403 not_owner_device` otherwise). The node is kept by the person's own agent (`world.person.lina_agent`), so the call answers `409 no_keeper` when none is set. The answer is `{name, code, expires_in}`.
   - On `lina-server`, run:
     ```sh
     lina-core node invite <name> --keeper <agent> --core <url>
     ```
   Asking again for a name that never joined replaces its unused code, so a code that ran out leaves nothing to clean up. A name that has joined is refused (`409 node_exists` from the route, an error from the command). The node shows in `GET /nodes` with `joined: false` from the moment the invite opens.
2. On the work machine, join and start the daemon:
   ```sh
   lina-node join <url> <code> [--room <n>] [--gpu <indexes>|none] [--gpu-slots <n>] [--unsteady] [--slow-link] [--unconfined] [--folder <path>]
   lina-node run [--folder <path>]
   ```
   `join` writes `state.json` (`0600`) under `~/.lina-node` (an older `~/.lina-runner` folder is moved to `~/.lina-node` on first start). Edit `state.json` and restart to adjust flags without re-joining. `lina-node run` polls every third of the lease (5m timeout on poll, 30s on other requests).

A node polls when it starts, again as soon as a proof changes the tools it offers, and otherwise every third of the lease. A run queued just after a poll is given at the next one, 30 s later with the default 90 s lease.

Every `POST /api/lina/node/poll` reports:
- `facts`: `os`, `arch`, `cpus`, `memory` (MiB), `slots`, `steady`, `fast_link`, `permissions` (`screen_recording`, `accessibility` probed on macOS), `gpus` (`nvidia-smi` or Apple silicon index 0), `gpu_slots`, `unconfined`, `user_setup`, `hostname` (the name the machine gives itself). Changes update `public.nodes.facts` and emit a `machine` event.
- `free_gpus`: GPU indexes with no active batch run or lingering process group.
- `failing`: installed tools failing self-proof (`kind`, `exit_code`, `tail`, `since`). Missing binaries or exit `126`/`127` are omitted from both `tools` and `failing`.

## A tool that breaks after an update

A tool that fails its proof (after a vendor update or any other change) moves from `tools` to `failing` on the poll that reports it. The node takes no new run on that tool, and the tool stays out of `tools` until a later proof passes. Runs already going on the tool end as they would, and runs that need other tools go on. The failure shows in `GET /nodes` under the node's `runners` (`state: failing`, with `kind`, `exitCode`, `tail` and `since`), which is what the nodes screen shows. It opens no to-do and no card, and the core asks the person nothing; the only word to the person is one line in the notices when a tool that worked stops working. The core does not roll the tool back: the vendor's updater owns the version.

## Placement, skills, and secrets

- **Placement.** `machine_can_take` (`crates/lina-core/src/goals/run.rs`) matches task needs (`goals.node_has`) and `free_gpus` (smallest fitting GPU for `gpu_memory` runs, requiring at least one free slot and deducting `gpu_slots`).
- **Work-kit skills.** Missing skills or a changed `LINA_HOME/skills` digest re-sync on poll. Skills render into `.lina-node`-marked `lina-<name>` folders inside the tool's skills directory; conflicts with tracked directories abort setup.
- **Upstream artifacts.** `after` task files mount read-only under `work/after/<task>/<name>`.
- **Secrets and pre-egress scan.** Task `secrets` resolve at claim (20s timeout outside DB lock), write `permissions.secret_uses`, arrive base64-encoded in `Given.secrets`, and inject as env vars only: a task that asks for a value as a file does not start, and no value is written to a file ([secrets.md](secrets.md#worker-runs-and-current-limits)). `tasks/<id>/secrets/` folders left by older nodes are removed on startup. `lina-node` masks `log.txt` as `[secret <ENV>]` and scans outgoing `git rev-list` commits/trees/blobs (`core.hooksPath=/dev/null`, `GIT_NO_REPLACE_OBJECTS=1`), `RESULT.md`, and staged uploads before transfer. Any match aborts the run as `unverified` (`cause: secrets: ...`) with zero data sent ([secrets.md](secrets.md#worker-runs-and-current-limits)).

## Current worker tools, confinement, leases, and files

- **Supported tools** (`crates/lina-core/src/goals/node_tools.rs`):
  - `claude` (binary `claude`, supports live stdin `notes` via stream-json)
  - `codex` (binary `codex`)
  - `cursor` (binary `cursor-agent`)
  - `antigravity` (binary `agy`)
  - `transcribe` (binary `transcribe`, requires `gpu_memory: 8000` and `steady`)
- **Confinement (`--unconfined`).** By default, coding tools run under their own built-in sandbox. On nodes started with `--unconfined`, when a tool's own sandbox cannot start (such as `cursor` or `antigravity`), `lina-node` runs the tool without its internal sandbox and instead confines its writes via Linux Landlock or macOS `sandbox-exec` to the run folders, the temp folders (`$TMPDIR` and `/tmp`) and the tool's own state folders under the home (such as `~/.cursor`).
- **Leases and holds.** Lease defaults to `90s` (`--lease`). Silent runs stay held for `max(--hold 1800s, min(run_elapsed, 12h))` before another node can claim them (`409 stale_claim` rejects late uploads from the stale claim).
- **Run end and quota backoff.** `POST /api/lina/node/runs/{run}/end` submits `RESULT.md` (`<= 64 KiB`), `line`, or a subscription usage-limit `limit_until` timestamp (which re-queues the same run with `not_before` instead of failing).
- **Large files and disk cap.** Files above 8 MiB (up to 5 GiB) upload via `POST /api/lina/node/runs/{run}/large-artifacts/{name}` (`202` signed `PUT` -> `204`) and download via `GET /api/lina/node/large-files/{sha256}` (`503 large_files_off` when no large-file store is configured). `lina-node fetch` caches files under `files/<sha256>` (`0444`, symlinked into `work/large/`), bounding `tasks/` and `files/` to `--disk` (default `50 GiB`, 30-day TTL).
