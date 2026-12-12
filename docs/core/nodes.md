# Nodes and worker runs (`lina-node`)

> Architecture: [Nodes and workers](../../ARCHITECTURE.md#nodes-and-workers)

The core places work, [storage](storage.md) keeps the results, and **nodes** run the work. Each work machine runs one `lina-node` daemon. A **worker** lasts for one task run. A replacement machine joins with its own capacity. No default, brief, or placement rule names a host.

## Placement design (#127)

This section describes the target. For the current host tools and slot counts, see [Current implementation](#current-implementation).

### What a node offers

| Source | Report |
| --- | --- |
| `lina-node` measures at join and refreshes on polls | `os` (`linux` or `macos`), `arch`, logical `cpus`, `memory` in MiB, and each GPU's `index` and `memory` in MiB. Linux in a virtual machine reports Linux. Windows is outside the supported set. |
| The person grants rights in the OS | `permissions` lists the grants the daemon actually holds. On a Mac, `screen_recording` and `accessibility` belong to `lina-node` on the work machine. |
| The person sets marks at join | **Unsteady** sets `facts.steady` to false. **Slow link** sets `facts.fast_link` to false. Both facts default to true. |
| The node checks tools and capacity | `tools` lists tools that passed proof. `failing` lists failed proofs. The node reports the confirmed mode and layout, free slots, free GPUs and whole-device load as applicable. |

The **Nodes** screen shows the last report, when it arrived, and the difference between approved and available capacity. A poll replaces the previous facts. A withdrawn grant or missing GPU immediately rules out new claims that need it. The node checks again before launch. An added GPU appears for review and stays outside the allocation until the owner confirms a revised layout.

### What a task requires

The planning agent sets the task's `needs`. Each skill can supply `needs` in its front matter, and the tool declares the same fields. For example, a planner can request `{"needs":{"memory":12288,"fast_link":true}}` for a large build with large inputs.

For `memory` (RAM) and `gpu_memory` (one GPU), the core takes the highest minimum in MiB across all sources. It combines all named `permissions`, requires each of `steady` and `fast_link` requested by any source, and rejects conflicting `os` values. A batch GPU tool always requires `steady`. Use `steady` for work that takes hours and `fast_link` for large transfers. These are hard requirements. A short task without them can start on an unsteady machine with a slow link without waiting for a better one.

If no joined node offers both the proven tool and a matching allocation, the run stays queued. The [item read](../api/goals.yaml) sets `no_node` and the goal shows `no machine can take this run`. Recheck on each change. Once a node qualifies, the message clears even if its matching slot is busy.

### Join proposal and fixed limits

`lina-node` measures the machine at join. On Linux the initial proposal is **Container slots**. Selecting native builds, screen use, or dedicated hardware as the intended workload changes the proposal to **Whole device**. A Mac always uses **Whole device**.

Count logical CPUs and round RAM down to whole GiB. Reserve capacity for the OS and daemon first. The initial tiers use multiples of a small slot so the owner can trade one large slot for four small ones at join.

| Allocation | CPUs | RAM (GiB) | GPU access |
| --- | ---: | ---: | --- |
| Host reserve | 2 | 4 | None |
| small | 2 | 4 | None |
| large | 8 | 16 | None |
| GPU | 4 | 8 | One dedicated GPU, up to its reported memory |

For containers, propose one GPU slot per selected device in index order while both budgets fit. While a large slot fits, allocate one and then a small slot if space permits. Fill any remaining space with small slots. Leave the remainder to the host. For example, 16 CPUs, 32 GiB and one selected GPU leave 14 CPUs and 28 GiB after the reserve. One GPU, one large and one small slot use exactly that budget.

After the join code is accepted (#93), **Nodes** shows the measured totals, marks, proposed mode, reserve and remaining capacity. On Linux the owner can switch between **Container slots** and **Whole device**. Show editable marks and GPU selection in both modes. Show editable tier counts for containers and the load and exclusivity rules for a whole device. Recalculate the remainder after each edit. Show any shortfall and disable **Confirm** if the proposal double-books a GPU, exceeds either budget or cannot fit one run. Until the owner confirms on an authenticated owner device, the node accepts no runs. Changing a confirmed split requires draining the node and confirming again. Idle slots keep their size and count.

### How the core places a run

The core filters by tool proof, needs and allowed mode. The work kit declares whether the task needs a native build, screen use or dedicated host access. Each requires a whole device. Portable work can use either mode. Third-party plugins require containers. Reject incompatible requirements before queueing. The node pulls the assignment on a poll.

- **Containers.** For ordinary work, choose the smallest free CPU slot that covers the RAM minimum, starting at small. A 12 GiB build needs large even on a host with ample free RAM. Never combine free slots. A batch run needs a GPU slot with enough RAM and one GPU meeting `gpu_memory`. Choose the smallest fitting free GPU. Each slot caps CPU time, RAM and device access. An out-of-memory kill ends only that run.
- **Whole device.** Take eligible runs in queue order. A screen, native build, batch GPU or other heavy run (above small limits) waits for the machine to empty and runs alone. Once it reaches the front, no light run can pass it. For light work, charge one small budget per active run. For an exclusive run, check its full requirements against capacity after the reserve. Admit the next only if both the uncommitted budget and current free CPU and RAM still cover it after the reserve. On unified memory, charge GPU and host memory against the same pool.
- **Batch order.** In either mode, the oldest queued batch that fits a free GPU goes first. Hold that GPU for one run until its processes exit. A job too large for that GPU keeps its place for a larger one.

### Long runs and stops

Poll every third of the lease even when full. A six-hour run renews every 30 seconds with the default 90-second lease. Lease expiry starts the [storage](storage.md) hold (#126). With the default settings, the hold equals the time from claim to lease expiry, with a 30-minute floor and a 12-hour ceiling. If the lease expires four hours into a run, the claim stays valid for four more hours.

While disconnected, finish only the work already held and keep its result locally. Reconnect within the hold to renew or submit under the same claim. After the hold, the core marks the run lost once, invalidates the claim and queues a replacement on an eligible node (#580). It rejects late results with `409 stale_claim` and tells the returning node to stop.

An explicit stop cancels the queued work or revokes the active claim immediately, without a retry. On the next successful poll the node stops the worker and its child processes, discards pending output and releases the allocation after exit. A disconnected node can keep computing until it hears the stop, but its result cannot count.

### GPU tools and services

Batch generation and transcription are LINA Worker runs. `lina-node` starts `lina-engine` with the pinned worker bundle and work kit in the assigned slot or whole-device environment. The kit runs the tool. The core schedules the run and verifies the result. Both modes use the same node outbound gate (#619).

A version check and the general upkeep proof cannot establish GPU use. Before offering a kit on a GPU, run its short synthetic fixture with the pinned model in that execution environment. Require a successful exit, actual execution on the assigned GPU, peak device memory within the declared requirement, and an output file that passes the kit's content check. CPU fallback fails. Repeat after a device, driver, tool, kit or model change. Until it passes, withhold only that combination and show the failure under **Nodes**.

Always-on services such as speech recognition, speech synthesis and embeddings have addresses behind the model transport. Only that transport needs the service addresses. The installation chooses where the services run. They consume no batch slot.

### Addresses and files

Each machine uses its configured address for the core and each storage service it may access. Machines on the same network can use a nearby endpoint for the same store. Only the core accesses the database and writes to the Forge. For large files the core signs a temporary URL for the reachable endpoint. The node transfers bytes directly to or from the external store. With the built-in store, the core's signed storage endpoint streams the bytes (#126). The run API carries a hash pointer and never relays the payload. Only the core commits verified results.

### Build order

Each row names a small follow-up. Names in the last column refer to earlier rows. Issue numbers refer to existing work.

| Name | Deliverable | Prerequisites |
| --- | --- | --- |
| Proposal | Measure resources and propose a supported mode and fixed counts. | Depends on: #127 |
| Confirmation | Extend the join flow from #93 with owner review and save the approved allocation. | Depends on: Proposal |
| Availability | Report changes to approved capacity and show them on Nodes. | Depends on: Confirmation |
| Slots | Enforce container limits and release only the affected slot after overrun. | Depends on: Confirmation, #111 |
| Placement | Match needs to the smallest free slot and distinguish a busy node from `no_node`. | Depends on: Availability, Slots |
| Queue | Admit light work by load and drain for exclusive whole-device runs. | Depends on: Availability, #111 |
| Proof | Run the kit fixture per GPU and report eligibility for that version. | Depends on: Slots, Queue, #163 |
| Batch | Dispatch GPU runs in queue order and hold each device until exit. | Depends on: Placement, Proof |
| Recovery | Exercise stop, reconnect and lost claims in both modes. | Depends on: Placement, Queue, #580, #126 |

## Current implementation

Today `lina-node` runs external tools directly on the host. The node initiates every connection to `lina-core` under [`/api/lina/node`](../api/platform-node.yaml) with `Authorization: Bearer <token>`. The core stores the SHA-256 hash of the node token.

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
- **Leases and holds.** `--lease` defaults to 90 seconds and `--hold` to 1,800 seconds. After lease expiry, another eligible node can take the run once `min(max(--hold, lease_until - state_at), 12h)` has elapsed. The 12-hour cap applies even when `--hold` is longer. A late upload from a superseded claim gets `409 stale_claim`.
- **Run end and quota backoff.** `POST /api/lina/node/runs/{run}/end` submits `RESULT.md` (`<= 64 KiB`), `line`, or a subscription usage-limit `limit_until` timestamp (which re-queues the same run with `not_before` instead of failing).
- **Large files and disk cap.** Files above 8 MiB (up to 5 GiB) upload via `POST /api/lina/node/runs/{run}/large-artifacts/{name}` (`202` signed `PUT` -> `204`) and download via `GET /api/lina/node/large-files/{sha256}`. With the built-in store the signed address is a path on the core, and `lina-node` sends the bytes to the core it polls ([storage.md](storage.md#built-in-transfers)). `lina-node fetch` caches files under `files/<sha256>` (`0444`, symlinked into `work/large/`), bounding `tasks/` and `files/` to `--disk` (default `50 GiB`, 30-day TTL).
