# LINA documentation map

This index maps every section of [ARCHITECTURE.md](../ARCHITECTURE.md) ([한국어](../ARCHITECTURE.ko.md)) to the detailed implementation and design docs in this repository, and lists development tools and operational runbooks. Implementation docs are maintained in English; only `MANIFESTO*.md` and `ARCHITECTURE*.md` carry Korean counterparts.

`scripts/ci/check_arch_doc_links.py` checks that both architecture files share line counts and heading positions, and that each mapped section ends with its index link. It checks relative Markdown links in the index and reference docs and matches each `Primary` entry to its `> Architecture:` header in both directions. `Design principles` (`Structure and execution`, `Data and memory`, `Safety and boundaries`) and the `Library and extensions` container heading are cross-cutting axioms and intentionally have no single implementing doc.

## Work, knowledge, and client contract

- **Primary:** [docs/core/goals.md](core/goals.md), [docs/core/pages.md](core/pages.md), [docs/core/storage.md](core/storage.md), [docs/core/views.md](core/views.md)
- **Supplementary:** [docs/core/channels.md](core/channels.md), [docs/api/goals.yaml](api/goals.yaml), [docs/api/platform.yaml](api/platform.yaml)
- Product loop across goals, Desk, Brain, Forge, automations, external channel ingestion, and proactive notices.

## Client-core UX contract

- **Primary:** [docs/design/cards.md](design/cards.md), [docs/design/chat.md](design/chat.md)
- **Supplementary:** [docs/core/goals.md#questions-nobody-answers](core/goals.md#questions-nobody-answers), [docs/core/talk.md](core/talk.md), [docs/core/README.md#telegram-bridge-lina-telegram](core/README.md#telegram-bridge-lina-telegram), [docs/api/talk.yaml](api/talk.yaml), [docs/api/goals.yaml](api/goals.yaml), [docs/api/world.yaml](api/world.yaml), [docs/api/permissions.yaml](api/permissions.yaml), [docs/api/platform.yaml](api/platform.yaml)
- Visual card and chat layout rules in `docs/design/`; core-side completion, unanswered-question, kind-label, and input-normalization contracts in `docs/core/` and `docs/api/`.

## Runtime layout

- **Primary:** [docs/core/README.md](core/README.md), [app/README.md](../app/README.md), [app/native/README.md](../app/native/README.md), [engine/README.md](../engine/README.md)
- **Supplementary:** [docs/install.md](install.md), [helper/macos/README.md](../helper/macos/README.md), [docs/core/mock.md](core/mock.md)
- Entry points for `lina-core`, `lina-server`, `lina-engine`, `lina-app`, native apps, `lina-telegram`, `lina-helper`, and the Magpie gateway.

## Storage layout

- **Primary:** [docs/core/storage.md](core/storage.md), [docs/store.md](store.md)
- Three-store placement, Forge, large-file store, backups, and consistency checks (`storage.md`); PostgreSQL schemas, RLS, and migrations (`store.md`).

## Device and execution boundaries

- **Primary:** [helper/macos/README.md](../helper/macos/README.md)
- **Supplementary:** [docs/core/README.md#owner-client-gate](core/README.md#owner-client-gate), [docs/core/nodes.md](core/nodes.md), [app/README.md](../app/README.md)
- Owner-device screen control (`lina-helper`), owner-client authentication gate, and client/helper/node role separation.

## Concurrency and failure recovery

- **Primary:** [docs/core/README.md](core/README.md), [docs/core/talk.md](core/talk.md)
- **Supplementary:** [docs/core/engine.md#process-isolation-and-lina-entry](core/engine.md#process-isolation-and-lina-entry), [docs/store.md](store.md)
- Single-core exclusive lock, event `seq` stream, `ETag`/`If-Match` settings locking (`core/README.md`); turn serialization, steering, and startup recovery (`core/talk.md`).

## Core domains

- **Primary:** [docs/core/talk.md](core/talk.md), [docs/core/goals.md](core/goals.md), [docs/core/pages.md](core/pages.md), [docs/core/channels.md](core/channels.md), [docs/core/world.md](core/world.md), [docs/core/permissions.md](core/permissions.md)
- **Supplementary:** [docs/store.md#schemas](store.md#schemas), [docs/core/voice.md](core/voice.md), [docs/api/talk.yaml](api/talk.yaml), [docs/api/goals.yaml](api/goals.yaml), [docs/api/world.yaml](api/world.yaml), [docs/api/permissions.yaml](api/permissions.yaml)
- Logical module and schema contracts for `talk`, `goals`, `memory` (`pages.md`, `channels.md`), `world`, and `permissions`.

## Core domain rules

- **Primary:** [docs/core/permissions.md](core/permissions.md), [docs/core/secrets.md](core/secrets.md), [docs/core/channels.md](core/channels.md)
- **Supplementary:** [docs/core/README.md#shared-core-platform](core/README.md#shared-core-platform), [docs/core/pages.md](core/pages.md), [docs/design/cards.md#questions-and-approvals](design/cards.md#questions-and-approvals), [docs/api/platform.yaml](api/platform.yaml), [docs/api/permissions.yaml](api/permissions.yaml)
- Shared core platform separation, approval-floor and snapshot/undo rules, secret isolation and redaction, memory trust grades, lineage cascade, and `leave-out`/`roster` rules.

## Sessions and execution flow

- **Primary:** [docs/core/engine.md](core/engine.md)
- **Supplementary:** [engine/README.md](../engine/README.md), [docs/core/goals.md](core/goals.md), [docs/core/talk.md](core/talk.md), [docs/core/mock.md](core/mock.md)
- `lina-engine` wire v1 protocol, [subagents](core/engine.md#subagents), `env_clear` process isolation, session files, and database cut-over runbook.

## Nodes and workers

- **Primary:** [docs/core/nodes.md](core/nodes.md)
- **Supplementary:** [docs/api/platform-node.yaml](api/platform-node.yaml), [docs/core/secrets.md#worker-runs-and-current-limits](core/secrets.md#worker-runs-and-current-limits)
- `lina-node` join/poll protocol, placement, worker runs, confinement, leases, and pre-egress secret scanning.

## Built-in library

- **Primary:** [library/README.md](../library/README.md)
- **Supplementary:** [library/base/how-lina-works.md](../library/base/how-lina-works.md), [library/base/talking-to-the-person.md](../library/base/talking-to-the-person.md), [library/base/cards-and-questions.md](../library/base/cards-and-questions.md)
- Certified built-in assets: base rules, composable playbooks, and work kits.

## Optional extensions (connectors, plugins, and custom skills)

- **Primary:** [docs/core/mcp.md](core/mcp.md)
- MCP server connectors and per-agent allowlists; third-party plugins and owner custom skills are tracked in follow-up milestones.

## Development and evaluation tools

- [docs/core/mock.md](core/mock.md): `lina-mock-magpie` scripted gateway and `scripts/mock-core.sh`
- [docs/core/voice.md](core/voice.md): `lina-core voice check` offline persona evaluation harness

## Operations and delivery

- [docs/install.md](install.md): installing and upgrading `lina-server`
- [docs/ci.md](ci.md): GitHub Actions workflows, required checks, and anti-slop lint rules
- [docs/delivery.md](delivery.md): issue, pull request, review, and merge-queue process
- [docs/versioning.md](versioning.md): alpha version scheme, release checklist, and version pins
- [docs/licenses.md](licenses.md): AGPL-3.0 licensing and inherited third-party notices
- [docs/upgrade-domain-names.md](upgrade-domain-names.md): one-time upgrade notes from `v0.0.1-alpha.1`
- [docs/design/README.md](design/README.md): rules for authoring design notes under `docs/design/` and `docs/core/`
