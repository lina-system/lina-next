# Work kits

> Architecture: [Built-in library](../../ARCHITECTURE.md#built-in-library)

A work kit is what a LINA Worker run is given for its task's kind of work. Each kit is one folder, `library/kits/<kind>/`, with four parts.

| Part | Where | What it holds |
| --- | --- | --- |
| Skills | Folders in [`../skills/`](../skills/) that the manifest names | The way into the kit: `SKILL.md` files, playbooks and principles. Skills stay in one place, so two kits can share one. |
| Code | `scripts/` in the kit's skill folders | Scripts, checks and small tools the skills call. A skill's files reach the core and the run at one version, so a run can try the check the core runs again. |
| Manifest | `manifest.yaml` | What the kit needs and what it may do. |
| Sample config | `config.sample.yaml` | A YAML mapping a new user can run the kit with. One owner's accounts, characters and thresholds are owner data in core storage and never sit in the kit. |

A kit changes only through a pull request. Nothing creates or edits one at runtime.

## The manifest

`kits::parse` (`crates/lina-core/src/kits.rs`) reads a manifest from the text the build holds and opens no file. Every key is required and an unknown key is refused, so a kit states what it does not use with an empty value.

```yaml
kind: sample
skills:
  entry: [start]
  listed: [measure]
  on_request: [panel]
  never: [desk-only]
tools: [read, bash]
machine: {gpu_memory: 24000}
outbound: [rental.example]
secrets: [RENTAL_KEY]
spend_limit: budget
paid_tools:
  - {tool: gpu.rent, service: rental, kind: metered, price: {per_gpu_minute: 20000}}
ask_first: [rent_gpu]
checks:
  proof: [artifacts, {rerun: measure/scripts/sizes.sh}]
  judged: [vote]
result: {artifacts: [images]}
origin: {source: lina, commit: lina, approval: merge, sandbox: true}
```

| Key | Meaning |
| --- | --- |
| `kind` | The kind of work. It equals the folder name. |
| `skills.entry` | Skills that are always on, through the worker prompt. At least one. |
| `skills.listed` | Skills in the run's skill list: names, or `all` for every skill the core ships. |
| `skills.on_request` | Skills given only to a run whose task names them. |
| `skills.never` | Skills no run of this kit is given, also when another skill calls them. |
| `tools` | The tools the kit's skills use. |
| `machine` | What the machine must have, in the fields a task's needs use (`os`, `memory` and `gpu_memory` in MiB, `permissions`, `steady`, `fast_link`). `{}` for none. |
| `outbound` | Hosts a run may send to, besides the core and the model gateway. It covers sending only: what a run may read is a separate matter the manifest does not state. |
| `secrets` | Names of the secrets the kit reads. The owner's config says which stored secret each name is. |
| `spend_limit` | `none` when the kit makes no paid call, `budget` when its paid calls run inside the budgets the person set. |
| `paid_tools` | Each paid tool with how its cost is estimated. The spend gate owns the shape of an entry. |
| `ask_first` | Steps a run takes only when its task allows them. |
| `checks.proof` | Deterministic checks the core runs again or verifies itself: `forge` (the forge's check of the branch), `artifacts` (the files the result names), `rerun: <skill>/<path>` (a script one of the kit's skills ships, by its path under [`../skills/`](../skills/)). |
| `checks.judged` | Checks a model judges, by name. |
| `result.artifacts` | What a finished run names under `artifacts` in `RESULT.md`. |
| `origin` | Where the kit comes from. A kit in this folder gives exactly the four values above. A plugin gives an https `source`, the full `commit` it is pinned to, `approval: owner` and `sandbox: true`. |

Rules the parser holds:

- A name (a kind, skill, tool, secret, step, check or artifact) is 1 to 64 ASCII letters, digits, `.`, `_` and `-`, and starts with a letter or digit. It is a YAML string, so a name such as `123` or `null` is written in quotes.
- A skill stands in one of the four skill lists, once.
- A host is a name and nothing else: no scheme, port, path or wildcard. It is at most 253 characters, in labels of 1 to 63 letters, digits and `-` that neither start nor end with `-`, and it is a name a URL can carry. It is no address, so its last label is not a number, and no name of this machine or its private network (a single label, `localhost`, `.local`, `.internal`, `.home.arpa`). It is held in lowercase, so two spellings that differ only in case are one host.
- `spend_limit: none` goes with `paid_tools: []`, and `budget` with at least one paid tool.
- `checks` names at least one check. A check a model judges can only be written under `judged`, so it is recorded as judged and never counts as proof.
- A `rerun` script belongs to a skill the kit gives a run. Its path is names joined by `/`, so it stays inside that skill's folder. The manifest names the script only, with no arguments.

## What the manifest does not do

A manifest declares. It approves nothing and runs nothing.

- **Spending.** `spend_limit` is a reference to the person's budgets and sets no amount. A valid manifest makes no paid tool callable: the parser hands on no entry of `paid_tools`, and whether a call runs is the spend gate's decision.
- **Sending.** `outbound` names candidates. Whether a send goes out is the node gate's decision.
- **Outward steps.** `ask_first` names the steps. Whether a run may take one is for its task to say.

The manifest is the ceiling, and the owner's config chooses inside it. A config says which stored secret a declared name is, which declared paid tools and sources are on, and the owner's order and thresholds. It adds no host, paid tool, secret name or machine permission: those come from the manifest alone, and a kit gains one through a pull request.

## Which skills a run is given

`Skills::gives(name, requested)` answers for one skill, where `requested` holds the skills the task names:

1. A skill under `never` is not given.
2. A skill under `on_request` is given only when the task names it.
3. Any other skill is given when `listed` is `all`, or when `entry` or `listed` names it.

The same answer applies to a skill another skill calls.

## The check on this folder

`crates/lina-core/tests/kits.rs` reads every kit folder here and fails when one lacks a part: a manifest that parses, a sample config that is a YAML mapping, a skill folder for each name in the four skill lists, and the file of each `rerun` script. It parses the example above too.
