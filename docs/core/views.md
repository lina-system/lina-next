# Views (`views`)

> Architecture: [Work, knowledge, and client contract](../../ARCHITECTURE.md#work-knowledge-and-client-contract)

A view is a small tool an agent builds for the person from a fixed toolkit and keeps in the Desk: a list to fill in, a choice among files, notes on them, a status filter (`crates/lina-core/src/views.rs`, lina#26). The person opens it in the app and the agent with its `view` tool, and both read and change the same records.

## What is kept, and where

- **Definition.** One file written by the core alone: `<repo>/<goal id>/<view id>/view.json` for a view of a goal, `<repo>/views/<view id>/view.json` otherwise. It names sources, components and actions of the toolkit and nothing else: an unknown component, option, field or action is refused when it is saved, and so is anything that would run or fetch. The id (`view_` and twelve hex digits) stays when the goal's folder moves to another repository. A section that is there in another shape than it has, a source whose name is not letters, digits, `-` and `_`, and a bound file in which two records share an id are refused as well, and nothing is saved.
- **Sources.** What is entered lives in files of its own. A `records` source is a JSON list of records (`<view id>/data/<source>.json`, made by the core, or a file the definition binds). A `files` source lists files that are in the Desk already, read only. A revised definition never writes a source, so an entry stays under a field the view no longer shows.
- **No second store.** A view is Desk files with the Desk's own history. The database keeps only what an agent is allowed (below).

## Versions

Every answer carries a `version` for the definition and for each source. It names the file, by its path and the commit that put it there, and its content, by the forge's version of the bytes ([storage.md](storage.md)). A write names the version its writer read:

- **Conflict.** A source that changed since it was read takes no write. The answer holds the records as they are now and the change that was tried.
- **Another file at the path.** A file removed and made again at the same path is another file, also with the same bytes: an edit from a screen that showed the old one is a conflict.
- **Sent again.** An edit carries an id its sender made once. Sent again after its answer was lost, it writes nothing and is answered with the source as it is now, on the file it was saved to only.
- **Missing.** A source whose file is gone takes no write until the view's agent revises the definition and names a file. The core never binds one by itself.

The definition and the file are read, the access asked and the change written under the forge's one lock for writes, so an edit does what the definition offers at the moment it is written. Making, revising and removing a view read and write under the same lock.

## Who may do what

The definition holds no access rule, so putting back an older definition gives nothing back. Access is asked on every open and every write:

- **An owner device** reads every source and changes records as the definition's `actions` allow. It does not write definitions. Another device with the session token reads, and the view it opens offers it `read` alone.
- **The view's agent** revises and removes its definition. It reads and changes a source only where it is allowed that file.
- **Another agent** has what the owner allowed it, file by file, until the owner takes it back. Allowed a source, it opens the view as a part: that source, the components that work on it alone, and its actions. The part says what the source's records take and names its files, and it says neither where the source is kept in the Desk nor the name of a source one of its fields points into. It gets neither the definition nor anything of the other sources, and it does not revise, remove or reuse the view. An allowance for the definition's own file lets it read the whole view; it still does not revise it.
- **An agent allowed nothing of a view** is told the view does not exist, whatever it asks.

`permissions.desk_grants` keeps what an agent is allowed on one Desk file (`crates/lina-core/src/permissions/desk.rs`). A row is one allowance: it names the commit that put the file at its path, so it holds for that file while its content moves on, and not for another file that takes the path, for a moved file, or for a view made from another. Taking it back stamps the row with who and when, and a later allowance is a new row, so the table is also the record of every allowance. The core adds a row for each file it makes for an agent's view. Besides its rows, an agent reads the files of the goals it keeps. `crates/lina-core/src/views/access.rs` puts the two together on every call: the ledger answers for what was allowed, the goals domain answers for who keeps a goal, and the world domain answers whether an agent exists.

### The owner allows a file

Three routes (`docs/api/permissions.yaml`), for a file of the inbox or of an area and never of the brain:

- `GET /desk/access?repo=&path=` answers who may read or edit the file now, each with `by`: `owner`, `core` (a file the core made for a view of that agent) or `goal` (a result of a goal the agent keeps, which is no allowance). It also names the file that is at the path now (`file`).
- `POST /desk/access/allow`, from an owner device, allows one agent to `read` or to `edit` one file. The request carries the `file` the screen showed: when another file took the path since, the answer is `409 file_replaced` and nothing is allowed. Asking for what is already in force changes nothing; another reach replaces it.
- `POST /desk/access/revoke`, from an owner device, takes back what the agent was allowed at the path.

Nothing is allowed by itself, and no agent asks for an allowance: the owner does it on a device.

## What the conversation shows of a call

A call of `view` shows in the conversation as a step (`ToolStep` in `docs/api/talk.yaml`): `making_a_view` for `make` and `reuse`, `opening_a_view`, `changing_a_view` for `revise` and `edit`, `removing_a_view`. The words beside it are only what the agent itself wrote for the person: the title of the definition it sends, or its `line` for a view made from another. A view's id and its place in the Desk are never shown, and no title is looked up for the step, so a call cannot show the title of a view its agent may not open.

## Calls

- **App** (`docs/api/goals.yaml`): `GET /desk/views`, `GET /desk/view?id=`, and `POST /desk/view/edit` for one change to one records source, from an owner device.
- **Agent**: the `view` tool with `do` of `make`, `open`, `revise`, `edit`, `reuse`, `remove`, and `guide`, which answers how a definition is written. It is offered in an agent's own conversation and not in a goal's session. `make` and `reuse` put a card in the chat that opens the view; a card keeps the title of its time and opens the view as it is now. `reuse` copies layout, fields and actions into a new view whose sources start empty.
- **Naming a view in a message** (`docs/api/talk.yaml`): a `reference` part with `kind: view` and the view's id, in the conversation of the agent the view belongs to. A goal's item conversation refuses it (`400 view_in_item_talk`).
