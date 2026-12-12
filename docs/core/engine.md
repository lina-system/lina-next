# Agent engine (`lina-engine`)

> Architecture: [Sessions and execution flow](../../ARCHITECTURE.md#sessions-and-execution-flow)

`engine/` is LINA's agent execution engine: an independent fork of [oh-my-pi](https://github.com/can1357/oh-my-pi) (forked at commit `e8c09171198f8efaff4aefd54c8ce892a529b742`, version `19.4.6`), MIT-licensed (`engine/LICENSE`), maintained directly for LINA with its own bun workspace (`engine/package.json`) and Cargo workspace (`engine/Cargo.toml`).

Today, `lina-core` spawns one `lina-engine` process per conversation turn or goal wake on the shared `LINA_ENGINE_HOME` (so the ~130 MB native add-on extracts once), while [ARCHITECTURE.md](../../ARCHITECTURE.md#runtime-layout) targets one process per session and worker runs on nodes (#163, #111).

## Build

From `engine/` after `bun install`:

| Build | Command | Output |
| --- | --- | --- |
| Development | `bun lina/build.ts` | host native add-on (`local` cargo profile) + `packages/coding-agent/dist/lina-engine` |
| Release | `bun lina/build.ts --release` | `release` cargo profile + binary |

Requires bun >= `1.4.4`, rustup (`engine/rust-toolchain.toml`), and cmake. Each supported target (`darwin-arm64`, `linux-x64`, `linux-arm64`) builds on its own OS.

## Wire protocol (v1)

`lina-core` and `lina-engine` communicate solely over engine stdin/stdout as UTF-8 JSON-line frames (`<= 64 MiB` per line, `type` string). Engine `stderr` drains separately (last 4 KiB redacted into core failure logs). Protocol version is `1` (`hello` -> `open`); version mismatch aborts immediately with error `version`. Core implementation lives in `crates/lina-core/src/wire/` (`frame`, `session`, `pump`, `lines`, `kept`).

### Frames the engine sends

| Type | Fields | Meaning |
| --- | --- | --- |
| `hello` | `version` | Engine started (always first). |
| `line` | `line` | Append one session line to store immediately. |
| `rewrite` | `from`, `lines`, `size` | Replace lines `[from..]` cleanly with byte-size check. |
| `tool_call` | `id`, `call`, `tool`, `arguments`, `subagent?` (`true`) | Run host tool; core responds with `tool_result`. `subagent` marks a subagent's call ([Subagents](#subagents)). |
| `ask` | `id`, `call`, `tool`, `arguments`, `tier` (`read\|write\|exec`), `targets?`, `server?`, `subagent?` (`true`), `search?` (`true`) | Gate an engine or MCP tool call, or a subagent's host tool call; core responds with `verdict`. `subagent` marks a subagent's call. `search` marks an ask about the files a running search found, which is not a call of its own. |
| `unasked` | `call`, `tool`, `arguments`, `subagent?` (`true`), `id?` | A call that failed before any `ask` or `tool_call` (an unknown tool, arguments its schema refused). A subagent's carries `id`, which the core answers with `counted` once it counted the call; the session's has none and gets no response. |
| `mask` | `id`, `texts`, optional `quote` (`source`, `count`), `files?` | Redact engine tool output texts before model sees them (`masked`). With `quote`, the first `count` texts are outside text (a web page, a search result, an MCP tool's answer) and come back inside the core's quoted `<external-data>` block, every line marked (lina#575). `files` are the absolute paths the texts came from (a read's file, the files a search shows); the core reads each itself and masks the lines of its private key blocks (lina#297). |
| `piece` | `answer` (assistant timestamp ms), `text` | Streaming text delta (`"\n"` between text blocks). |
| `usage` | `model`, `input`, `output`, `cache_read`, `cache_write`, `cost?`, `started_at`, `duration_ms`, `first_token_ms?`, `failed`, `subagent?` (`true`) | Model call usage/timing for every completed, stopped, or failed assistant call, including each request of a subagent the `task` tool starts (`subagent: true`, no `first_token_ms`). |
| `read` | `tool`, `call`, `kind` (`file\|web_page\|tool_result`), `source`, (`text` or `sha256`+`bytes`) | File/page/MCP/web_search ground record (`<= 8 MiB` inline text, larger digested). The first one that is not a `file` marks the turn: `talk.turns.outside_tool` and `outside_call` (lina#575). A subagent's reads arrive under the `call` of the `task` call that started it. |
| `settled` | `says`, `outcome` (`completed\|stopped\|failed`), `error?` (`message`, `status?`, `retry_after_ms?`, `model_call?`, `images?`) | Turn finished; reconciles counted `say`/`retry` frames. |
| `held` | none | Paused cleanly after `hold`: no model request of the session or of any of its subagents will go out. Sent once. |
| `error` | `name` (`version\|malformed\|unknown_frame\|failed`), `message` | Fatal engine error; process exits. |

Example frames (verified by `crates/lina-core/tests/engine_local/wire.rs`):

```json
{"type":"hello","version":1}
{"type":"line","line":"{\"type\":\"message\",\"role\":\"user\",\"text\":\"Is the build green?\"}"}
{"type":"rewrite","from":0,"lines":["{\"type\":\"message\"}"],"size":19}
{"type":"tool_call","id":"c1","call":"call_1","tool":"search","arguments":{"query":"build status"}}
{"type":"ask","id":"a1","call":"call_2","tool":"write","arguments":{"path":"[release/notes.md]","content":"Ship it."},"tier":"write","targets":["/srv/build/release/notes.md"]}
{"type":"mask","id":"m1","texts":["1:db postgres://reader:invented@db.example/app"]}
{"type":"piece","answer":"1767225600000","text":"The build is "}
{"type":"usage","model":"example-large","input":1200,"output":85,"cache_read":0,"cache_write":0,"cost":0.0049,"started_at":1767225600000,"duration_ms":2300,"first_token_ms":410,"failed":false}
{"type":"read","tool":"read","call":"call_1","kind":"file","source":"/srv/work/notes/plan.md","text":"The plan.\n"}
{"type":"settled","says":1,"outcome":"failed","error":{"message":"429 slow down","status":429,"retry_after_ms":120000}}
{"type":"held"}
{"type":"error","name":"unknown_frame","message":"no frame is named \"pause\""}
```

A subagent's requests are recorded like the session's own: one `public.model_calls` row per `usage` frame, with the turn's model, tied to the turn that started the subagent. A subagent runs at the turn's model and effort, so the row needs no effort of its own. A `usage` frame with `subagent: true` writes that row and nothing else: it does not change the usage stored with the turn, which the next turn's compaction trigger reads, it does not feed the retry state, and it does not count toward the conversation's length.

A file or page that a tool of the session reads is kept as a row of `memory.sources` when the tool row of its `call` is written, with the bytes read at the call and the same masking as the rest of the turn. A subagent's reads become sources of the turn that started it, linked to the tool row of the `task` call, so one `task` call with several subagents holds the sources of all of them.

### Frames the core sends

| Type | Fields | Meaning |
| --- | --- | --- |
| `line` | `line` | Replay stored session line after `hello` and before `open`. |
| `open` | `version`, `system_prompt`, `tools`, `models`, `model`, `effort` (`none..max`), `session` (letters, digits and hyphens, starting with a letter or digit: it names a folder), `mcp_servers`, `tool_limit?`, `result_max`, `env?`, `ended_lines?`, `subagents` (`depth`, `at_once`, `answers`, `turn_requests`), `agents` (`name`, `description`, `prompt`) | Open session with fixed system prompt, host tool schemas and load modes, gateway models, MCP servers ([mcp.md](mcp.md)), the result bound ([Result bound](#result-bound)), turn env, the limits on its subagents, and the agents `task` offers beside the engine's own ([Subagents](#subagents)). |
| `say` | `text`, `images?`, `when` (`now\|after`), `notes?`, `may_end_empty?` | User input (with `notes` on turn opening only). Images normalize to `200..1568` px / `<= 500 KiB` when supported. `may_end_empty` lets the turn end on one empty model stop; without it the engine asks the model again for a final answer. |
| `stop` | none | Abort active turn and queued unstarted `say` frames; settles as `stopped`. The core sends no more of the answer from the moment it stops, and ends an engine that has not settled 1 s later, so a stop ends the turn within 5 s whatever the size of the answer. The stored reply keeps only the text the stream sent: the core marks the stop's place among what the engine reported, sends nothing after it, and cuts each answer line after it to the text sent before the line is stored, so no store, however slow, holds text the person was not shown. |
| `hold` | none | Pause before the next model request of the session once background commands finish, and before the next one of each running subagent; responds `held`. |
| `retry` | `images?` (`false`), `may_end_empty?` | Retry failed turn without re-adding user row or re-running completed tool calls. `may_end_empty` as on `say`, for a turn run again on a fresh engine. |
| `tool_result` | `id`, `text`, `is_error`, `note?` | Host tool response. The engine adds `note`, the core's own words, after `text` as a part of its own. |
| `verdict` | `id`, `verdict` (`allow\|block`), `reason?`, `note?` | Approval decision for `ask`. The engine adds the `note` of an `allow` after the tool's result as a part of its own. |
| `masked` | `id`, `texts` | Redacted strings from `crate::permissions::redact` for `mask`. |
| `counted` | `id` | The core counted the call of a subagent's `unasked` frame `id`. When the count ends the turn, `hold` comes first. |

Example frames (verified by `crates/lina-core/tests/engine_local/wire.rs`):

```json
{"type":"line","line":"{\"type\":\"message\"}"}
{"type":"open","version":1,"system_prompt":"You are the build helper.","tools":[{"name":"search","load_mode":"essential","description":"Searches the notes.","parameters":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}],"models":[{"id":"example-large","api":"openai-completions","base_url":"http://127.0.0.1:4000/v1","api_key":"invented-key","context_window":200000,"max_output":8192,"reasoning":true,"images":true}],"model":"example-large","effort":"medium","session":"0f8b2c4e-6a1d-4e2b-9c3f-5d7a8e1b2c4d","mcp_servers":[{"name":"notes","load_mode":"discoverable","tool_modes":{"find":"essential"},"command":"notes-mcp","args":["--read-only"],"env":{"NOTES_DIR":"/srv/notes"},"timeout_ms":10000},{"name":"tracker","load_mode":"discoverable","url":"http://127.0.0.1:4100/mcp","headers":{"Authorization":"Bearer invented-key"}}],"tool_limit":60,"result_max":32000,"env":{"DEPLOY_TOKEN":"invented-token"},"ended_lines":12,"subagents":{"depth":1,"at_once":4,"answers":30,"turn_requests":120},"agents":[{"name":"checker","description":"Checks one claim against the notes.","prompt":"You check one claim."}]}
{"type":"say","text":"Is the build green?","images":["data:image/png;base64,aGVsbG8="],"when":"now","notes":"Today: Thu 2026-01-01."}
{"type":"stop"}
{"type":"hold"}
{"type":"retry","images":false}
{"type":"tool_result","id":"c1","text":"The last build passed.","is_error":false,"note":"Note: this is the third identical `search` call in this turn. A fourth will not run, and a fifth ends the turn."}
{"type":"verdict","id":"a1","verdict":"allow","note":"Note: this is the third identical `read` call in this turn. A fourth will not run, and a fifth ends the turn."}
{"type":"masked","id":"m1","texts":["1:db postgres://reader:***@db.example/app"]}
```

### Tool discovery

Each host tool in `open.tools` has a `load_mode`. Each MCP server supplies a `load_mode` for tools it reports at startup. Its optional `tool_modes` map overrides that default by original tool name, before the engine adds the server prefix.

The core chooses which host tools need a schema on every request. It only marks tools the session already has.

| Package | Essential host tools | Purpose |
| --- | --- | --- |
| Conversation | `clarify`, `goal_open`, `open`, `remember`, `search`, `todo_open` | The tools in the basic conversation set |
| Goal | `goal_set`, `open`, `plan`, `search`, `todo_open`, `verify` | Read evidence, plan the work, ask a question, and check the result |
| Worker | `lina_recall`, `lina_open` | The two reads in the worker contract (#163). See [current worker execution](nodes.md). |

An `essential` tool carries its schema on every request. The `tool_search` description lists the `discoverable` names in order. A query that matches several tools returns their names. A single match returns the tool's schema in the search result. The model calls that tool by its original name on the same execution path, with the same checks and approvals.

Each subagent builds its own catalog from the same tools as the parent. The list stays fixed for the session. A lookup adds a result after the prompt and earlier messages. Changes to an MCP server's list take effect on the next `open`.

### Subagents

A subagent that the `task` tool starts is its session narrowed (lina#582):

- **Prompt.** Its system prompt is the session's `system_prompt` byte for byte, then one block (`engine/lina/subagent-block.md`): it is a subagent of that session for one piece of work, it answers with the result, which goes back to the session and not to the person, it asks the person nothing and starts no subagent, its agent's text as its role, and the `context` of the `task` call. The engine's own prompt is not used. The gateway models the core gives (`openai-completions`) take the two as one system message joined by a blank line, or as two system messages where the model takes several, so either way the session's prompt is the prefix of the subagent's.
- **Tools.** Its requests carry the session's tools: the same names, schemas and descriptions in the same order, host tools included. Every call it makes is an `ask` marked `subagent`, a host tool's too, and a host tool's `tool_call` that follows is marked as well.
- **Rights.** The core refuses `task` (with depth 1 a subagent starts no subagent) and every host tool except the ones that only read: `open`, `search`, `skill_view`, `skills_list` and `work_list` (`crates/lina-core/src/talk/subagent.rs`), also when a marked `tool_call` comes without an `ask`. A host tool call that would ask the person is refused. Any other call meets the rules of its turn: in a conversation its policy, grants and cards, as a call of the session would; in a goal turn only reads pass. The refusal is the tool's result, and the subagent goes on in the next round.
- **Limits.** The core sets four limits in `open`, and the engine holds each as a hard stop: subagents nest at most `depth` deep, so a subagent at that depth starts no subagent: it keeps `task` in its tools, so they stay its session's, its `task` call is asked of the core like any call, and the engine refuses it after the answer (the core refuses the ask too, see Rights); `at_once` subagents of a turn run at the same time and the rest wait their turn; one subagent makes at most `answers` model requests; all subagents of a turn make at most `turn_requests`. A subagent stopped by a limit ends with a result that says which limit and what it had written so far, and a later `task` call of a turn whose subagents have made `turn_requests` is refused. The counts start again with each turn.
- **Agents.** `task` offers the engine's bundled agents and the agents of `open.agents`, by name with their description; one of the core's replaces a bundled one of the same name. An agent's text is the role in the subagent's block. No agent file is read from disk.
- **Hold.** A `hold` stops each running subagent before its next model request. It ends with a result that says it was paused before it finished, so the `task` call settles with a line the core keeps, and the session holds at its own next request. `held` follows once.

## Result bound

One tool result reaches the model whole or not at all: the gateway route swaps a result above about 50,000 characters (it measured 50,000 whole and 56,000 swapped) for a file on the gateway's own machine, which the model cannot read from here. So no single result the core or its engine sends passes `result_max` UTF-8 bytes, 32,000 (`crate::tools::RESULT_MAX`; bytes are never fewer than characters, so the bound holds however the route counts). A larger result is saved in full and becomes one block: `<lina-saved-result>` with its size in characters, `LINA saved all of it to: <path>`, and a preview of its first 1,500 characters. The model pages the file with `read`. The route's own notes also name a saved file, so LINA's block opens with a tag of its own, and the base text (know-7) tells the agent that only that block's file is its to read.

- **The core** writes the block for the result of a host tool, or of one tool's own budget in characters (`tools/budget.rs`), under `LINA_HOME/tool-results/`.
- **The engine** writes the same block for every other result, errors included, a subagent's too, at the session's result boundary (`boundToolResult`, applied after redaction, so the file holds what the model would have seen). That boundary also takes the results the loop makes itself, which no extension sees: a validation error, which quotes the arguments the model sent, an unknown tool, an abort. The file goes under `<TMPDIR>/tool-results/<uuid>.txt` with mode `0600`. Images stay. `TMPDIR` is the conversation's scratch folder on app chats and the core's own on a goal's turn; the core's read rules judge a path in either as they judge any file outside `LINA_HOME`'s credential stores.
- **Spills.** The engine keeps a result of its own tools near 24 KB (`tools.artifactSpillThreshold` 24, 10 KB of head and of tail) and saves the rest as `local://N.log`. The `ask` frame for a `read` of that URL carries the file's absolute path, so the core's read rules can judge it.

## Owner input

Owner input normalization, masking, `@file:`/`@url:` references, forwarded text, client-made idempotency IDs, and steering rules live in [talk.md](talk.md#owner-input).

## Process isolation and `lina` entry

- **Cleared environment.** `wire::pump` spawns `lina-engine` in its own process group with `env_clear()`, passing only `PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`, `TMPDIR` (`LINA_HOME/scratch/<conversation>` for app chats), `LINA_ENGINE_HOME` (`LINA_HOME/engine`), and `PI_NATIVES_DIR` (`LINA_ENGINE_HOME/natives`, plus Landlock env when held under Landlock). Core credentials (`LINA_STORE_*`, `LINA_APP_TOKEN`, `MAGPIE_API_KEY`, `LINA_LARGE_FILES_*`, `LINA_PUSH_VAPID_PRIVATE_KEY`, `LINA_SECRETS_TOKEN`, `OP_*`) never enter the engine environment.
- **Reaping and errors.** Closing stdin lets a healthy engine exit within stop grace before the core kills its entire process group (`SIGTERM`/`SIGINT` kills all live engines). Protocol/process errors: `malformed`, `unknown_frame`, `version`, `out_of_order`, `no_hello` (60s), `exited`, `unsettled` (5s), `engine`, `size`, `reopened`, `store`.
- **Working folder.** The engine runs in its agent's folder, or else in `LINA_HOME/work/<conversation>` ([permissions.md](permissions.md#where-a-terminal-starts)), never in `LINA_ENGINE_HOME`.
- **`lina` entry.** `engine/lina/bin.ts` bypasses the interactive CLI/TUI and requires `LINA_ENGINE_HOME` plus the `lina` subcommand. Every tool call of the engine or an MCP server emits `ask` before running, and the engine's own repeat guard is off; shell tools inherit `tool_limit`; relative `file_path` resolves under the working directory or `TMPDIR` without expanding `~`.
- **Turns, goals, and subagents.** Conversation and routine turns replay `talk.session_lines`, support mid-turn `now` steering and queued `after` messages, and retry transient gateway errors (`429`/5xx). The core keeps no list of unanswered messages: an owner message awaits while its turn has ended, no turn since has ended with a reply (or a question to the person), and no turn has carried it (`native.carried`). The next turn of the conversation carries what awaits as a quoted block of each message's time and text, labelled as messages still awaiting a reply, not as instructions, and a completed turn that ends with one is followed by one more quiet turn that carries it. A message is carried once, so the agent may end that turn without a reply; a stopped turn's messages count as carried, a failed or crashed turn's do not, and the list survives compaction and restart because it is read from the stored rows. Goal wakes open empty sessions with a fresh `[LINA goal]` digest. The core counts every tool call of a turn, in `crates/lina-core/src/talk/repeats.rs`, by tool and arguments (keys sorted), once per call of the session or of its subagents: at the call's `tool_call` or `ask`, or at `unasked` for a call that failed before either (an unknown tool, bad arguments). A search's asks about the files it found and a subagent's `tool_call` after its own `ask` are not counted again, so no call id is matched across agents, which can share one. The third identical call runs with a `note` that a fourth will not run, the fourth and later are refused without running (the reason is the result), and the second refusal of a call ends the turn as failed with cause `repeated`: the core sends `hold`, then the refusal, then `stop`, so the engine makes no model request after the refusal. A subagent's next model request waits until the core has sent `counted` for each of its own `unasked` calls, so a subagent cannot ask again while the core is still counting the call that ends the turn (lina#844). The wait ends at a `hold` or `stop`, at the next turn, or when the subagent is cancelled, and a count that has not come within 60 seconds stops the subagent; none of these lets it make another request. A run of a worker on a node (an external CLI) is out of reach: the core never sees its calls. A subagent's calls are asked of the core like the session's, so they count toward its turn. A subagent the engine starts with the `task` tool keeps its session and its answer in memory: the engine writes no file for either, and the core keeps what it answered as the masked `task` result line of the session that started it. A long answer is not shortened to a preview with a pointer to a file: it reaches that session in the result itself, cut only at the engine's output cap of 500 KB or 5000 lines, where the result keeps the end of the answer and says the start is missing.
- **Files of a session.** The session's lines are the core's, so the engine writes no session file. What a tool leaves in the session's folder it keeps in `LINA_ENGINE_HOME/sessions/<session>/`, where `<session>` is the `session` of `open`: the conversation's id, the same for every turn of it, so a saved output a result names (`local://<n>.log`) is still there in a later turn, and new ones get new numbers. The folder holds the saved copy of a long `bash` output, files a tool or command writes to `local://`, and what a tool saves for later reading (`url-search/`, `mcp/`). After each call the engine sends every text file the call wrote in the folder through a `mask` frame and rewrites it with the answer, or with a note that it is not kept when the core does not answer. Media a tool saved is not text and is kept as it came. A file is masked once no call of the session or of its subagents is running, at the latest when the last call of the turn ends. A reply of a woken subagent that is over 12,000 characters is not written at all: the engine masks it whole and shows its first 4,000 characters with no pointer to a file. The engine removes nothing when it ends; the daily removal pass removes each file of `engine/sessions/` a day after its last write, and the folders that leaves empty, with one log line for each file.
- **No provider sign-in or silent startup requests.** Models arrive only via `open` pointing at the configured Magpie gateway. `engine/lina/checks/provider-login.ts`, `engine/lina/test/no-provider-login.test.ts`, and `engine/lina/test/startup-requests.test.ts` enforce zero OAuth login paths, zero stored provider tokens, and zero pre-call outbound requests.

## Cut over a database

Run these steps once on a database that holds conversation message rows without `talk.session_lines`. Steps 2 to 7 require `LINA_STORE_OWNER_DSN` because `lina_app` cannot see every row.

1. Stop `lina-core` and anything else writing to the database.
2. Back up the database and Forge repositories with `lina-core storage backup <folder> --forge <git url with {repo}>` (`--store-container <name>` for a store in Docker; [storage.md](storage.md)). Keep the previous binaries and `skills/` aside.
3. Run `lina-core migrate` with the new release.
4. Record pre-backfill counts: `lina-core data report before.json`.
5. Backfill session lines: `lina-core data lines`.
6. Compare before and after: `lina-core data report after.json --before before.json` (must exit `0` with `only additions`).
7. Verify every agent's conversation through the real engine: `lina-core data read-back --engine <lina-engine>`.
8. Start `lina-core serve --listen <addr> --engine <lina-engine>` with the instance's flags.

### The way back

If step 6 or step 7 fails, or the new release misbehaves:

1. Stop `lina-core` and close all connections to the database.
2. Drop the database and restore `<backup>` with `LINA_STORE_OWNER_DSN` (never pass `--no-owner`):

   ```sh
   pg_restore --create --dbname postgres <backup>
   ```

   For a store in a Docker container, use its tools: `docker exec <container> dropdb -U lina --force lina`, then
   `docker exec -i <container> pg_restore -U lina --create --dbname postgres < <backup>`.

3. Run `lina-core storage check --forge <git url with {repo}>` ([storage.md](storage.md)).
4. Restore the previous release binaries and `skills/` and start the previous build.
