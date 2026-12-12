# How a view is defined

A view is a small tool for the person, kept in the Desk: one definition that says which sources it shows, with which
components, and which changes it offers. You write the definition; the core checks it and keeps it. What the person
or you enter lives in the sources, so revising a definition never loses an entry.

A definition names parts of this toolkit only. Anything else is refused with the name of the part: no script, no
address, no command, no component of your own.

```json
{
  "title": "Review queue",
  "sources": {
    "items": {"kind": "records", "fields": {
      "title": {"type": "text"},
      "state": {"type": "choice", "options": [{"value": "waiting", "label": "Waiting"}, {"value": "done", "label": "Done"}]}}}
  },
  "layout": [
    {"id": "new_item", "kind": "input", "source": "items", "fields": [{"key": "title", "label": "What to review"}]},
    {"id": "queue", "kind": "collection", "source": "items", "fields": [{"key": "title", "label": "Item"}, {"key": "state", "label": "State"}]},
    {"id": "by_state", "kind": "status", "of": "queue", "source": "items", "key": "state", "filter": true}
  ],
  "actions": {"items": ["add", "set", "remove"]}
}
```

## sources

Each has a name of your choice, of letters, digits, `-` and `_`.

- `{"kind": "records", "fields": {…}}`: a list of records the view reads and changes. The core makes its file. To
  bind a file that exists, add `"file": {"repo": …, "path": …}`: a JSON list of objects, each with an `id`.
  Field types: `text`, `number`, `date` (`YYYY-MM-DD`), `bool`, `choice` with `options` of `{value, label}` (the value
  is stored, so a label can be renamed later), `item` with `"of": <a files source>` (the id of one of its files),
  `items` with `"of"` (a list of such ids).
- `{"kind": "records", "single": true, "fields": {…}}`: exactly one record, with the id `one`. It holds a choice.
- `{"kind": "files", "files": [{"id": "f_a", "repo": …, "path": …}]}`: files that are in the Desk already, read
  only. You name only files you may read. The `id` stays when you bind another file to it later.

## layout

Components in the order shown. Each has an `id` that you keep when you move or change it, a `kind`, and may have a
`label`, the name the person tells it by when two look alike.

- `collection`: the records of `source` as a list. `fields` is a list of `{key, label}`; `hide` lists keys not shown.
- `input`: a form that adds a record to `source`, with `fields` as `{key, label}`.
- `choice`: the person picks among the files of `of` (a files source). `source` is a single records source and `key`
  one of its fields: an `item` field with `"one": true`, an `items` field otherwise.
- `preview`: shows the files of `of`. `"labels": "hidden"` hides their names, for a blind comparison.
- `memo`: notes on each file of `of`, kept in the records of `source`, with `fields` as `{key, label}`.
- `status`: counts the records of `source` by the choice field `key`, for the collection `of`; `"filter": true` lets
  the person filter that collection by it.

A field's label is in the layout and its type in the source, so two components may show one field.

## actions

For each records source, which of `add`, `set`, `remove` the view offers. A single source takes `set` alone.

## Calls

- `make` with `definition` and `line` answers the view with its `id`, the `version` of the definition, and each
  source with its `version` and records. `goal` puts it in the folder of a goal you keep.
- `open` with `id` answers the same, as it is now. `can` says what you may do with each source now. A view of
  another agent answers only the `part` you were allowed: its sources, the components on them, their actions. A
  file of such a part has a `name` and no place in the Desk, and a field that points into a source you were not
  allowed names no `of`.
- `revise` with `id`, the whole new `definition` and `base`, the definition's `version` you read. Keep `lina_view`,
  `id`, `owner` and `goal` as `open` gave them, and each source's `file`. Entries stay, also under a field you no
  longer show. A source whose file is gone is bound again here, by naming a file.
- `edit` with `id`, `source`, `base` (the source's `version` you read) and `change`: `{"add": {"values": {…}}}`,
  `{"set": {"record": <id>, "values": {…}}}` or `{"remove": {"record": <id>}}`. When the source changed since you
  read it, nothing is written and the answer holds its records as they are now: look at them, then send the change
  again with the new `version` if it still applies.
- `reuse` with `id` and `line` makes a new view with the same layout, fields and actions and none of the entries.
- `remove` with `id` and `base` removes the definition. Its sources stay in the Desk.
