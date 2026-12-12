# Goals, driver loop, and run verification

> Architecture: [Core domains](../../ARCHITECTURE.md#core-domains), [Work, knowledge, and client contract](../../ARCHITECTURE.md#work-knowledge-and-client-contract)

Goals and tasks live in the `goals` schema (`crates/lina-core/src/goals.rs`, shared across agents without agent RLS; see [docs/api/goals.yaml](../api/goals.yaml) and [docs/api/platform.yaml](../api/platform.yaml)). Every committed state change appends an event to `public.events`.

## Goal sessions and the driver loop

A goal owns a dedicated `goal` session (`crates/lina-core/src/goals/{goal,drive}.rs`) that plans tasks, reviews outcomes, and writes reports without executing work directly. Each goal wake opens an empty `lina-engine` session with a fresh `[LINA goal]` status digest (`goal_stand`, decisions, tasks/runs, proven node tools, open/answered to-dos, recent owner chat context, and `Why you are woken`).

A plan change names the goal turn that saved it, in its own transaction: `goals.tasks.added_turn`, `goals.tasks.dropped_turn` and `goals.decisions.turn_id` (migration 0231, lina#827). What a turn saved is read from those, never from its words or its call results, so a turn that ended before it finished either saved a change, with its id, or did not. Its other calls are known only by their `talk.tool_calls` rows: one that ended `unknown`, whose result was never kept, or that returned an error (a tool may change something outside before it fails), may or may not have changed something; a `plan` that returned an error saved nothing, its change being one transaction. A turn stored before migration 0231 (`talk.turns.changes_named` false) left its plan changes naming no turn: its plan calls count among those whose changes are not known, never as calls that changed nothing. As the turn starts, a note (`talk::attempts::note`, after the words told to it are stored) lists, for the earlier attempts at the instruction the turn reads, what each saved, that nothing was saved, or that a call may or may not have run; and, for the conversation's turns since its last finished one that ended before they finished, the same. An earlier attempt reads the same instruction: the message the turn reads, the messages it retries (`native.retry_of`, set only by the client) and the messages that retry those, and each goal turn such a message was told to (`native.told`, and `native.tried` for the turns it was told to before). Words alike in two messages link nothing. In a turn with earlier attempts, `plan` adds no task an attempt saved under the same title, whatever became of it since, and records no decision an attempt saved in the same words; its result lists what it kept. A model that asks for the change again in a turn with no earlier attempt, such as a new message the client did not link, makes it again.

`drive::pass` runs at startup, on commit events, and on a 10s tick (`--goal-driver off` disables it in tests):
1. Verify `checking` runs, end each question whose wait is over with its recommendation (see [Questions nobody answers](#questions-nobody-answers)), and release due held judgements.
2. For each `open` or `stopped` goal:
   - **Owner input:** wake (uncounted) on untold owner messages (unless the last `tries = 3` wakes failed) or newly answered goal to-dos.
   - **Limits:** hitting `runs = 40` or `wakes = 60` stops the goal and opens a `limit:<goal>` to-do (`continue`/`stop`, `continue` recommended).
   - **Auto-retry:** a core-rejected non-`lost` run with no open to-do queues one automatic retry up to `attempts = 3`.
   - **Start tasks:** queue ready `planned` tasks (dependencies done, no open to-do) while active runs `< live = 3`.
   - **Wake:** wake the goal session when `reading == running`.
   - **Stuck:** `3` consecutive wakes with no record change mark the goal `stuck` and open a `stuck:<goal>` to-do (`change`/`stop`, `change` recommended).

A goal session does a short look-up itself with a `task` call, which starts a subagent held to reads like the session. Longer work is a task planned as a run on a machine. `plan` refuses a task with the tool `subagent`. Migration `0217` ended the runs and dropped the unstarted tasks of that tool that an older core left.

## How the watcher checks area decisions

When the configured watcher reads the goals, it checks open goals with a valid area. It uses the shared `concept` page at `areas/area-<hash>.md`. The hash is the lowercase SHA-256 of the exact area name in UTF-8. The title must match the area. Only current `owner` lines from the file with a message reference in `memory.line_sources` count. The watcher reads no source messages.

The check runs locally. It recognizes a single required value for the same subject, a command and its direct prohibition, or an explicit replacement for the same use. For example, "The only output format is PDF" rules out "The only output format is PNG". A preference or a different subject does not establish a conflict. The check handles a limited set of English and Korean forms. It skips ambiguous evidence and does not infer paraphrases.

A conflict with an agent or default decision adds one `goals.decisions` row. Its `area_correction` object points to the original decision, page path and line. The goal digest and `goal.decided` use the current sentence in the original position. `goal.decisions` keeps the history. If the source disappears, the original decision applies again and the history stops showing the withdrawn line.

The current watcher can call `goals::drift::undo` with the open goal and the correction row ID. It restores the original decision once. The same line cannot reapply that correction. Neither operation changes the page, opens a to-do or sends a message.

## Questions nobody answers

Every question an agent asks outside the gate carries a recommendation (lina#112). `clarify` refuses a question without one, and `todo_open` refuses a decision with options without one, judgements included. A to-do that asks the person to do something and offers no options needs none. When nobody answers, the work goes on with the recommendation:

| Where it was asked | Wait (`goals.todos.auto_at`) | When nobody answers | Record |
| --- | --- | --- | --- |
| A goal's session (`todo_open`) | none | The call's result carries `go_on_with`, the recommendation; the to-do stays open and its card stays answerable, and it does not wait on the person (below). | A `goals.decisions` row with origin `default`. |
| A conversation (`clarify`, `todo_open`) | `LINA_QUESTION_WAIT_SECS` (300 by default), counted from when the card is shown, or the person's next message, whichever comes first | `drive::pass` (or the next message) ends the to-do with `ended_by = 'core'` and the recommendation as its answer, and the agent gets a turn that says so. The card stays answerable. | On a goal, a `goals.decisions` row with origin `default`; otherwise the to-do alone. |
| An approval card, or a matching of people's accounts (`linking`) | never | The question waits for the person; the store refuses an `auto_at` on it (`todos_gated_wait`). | None. |

- **The next message.** A clarification card is answered by a message sent as a reply to it, or one whose whole text is one of its options by label or number when no other open card has that option. Any other next message ends the wait: the question goes ahead on its recommendation, and the turn of that message is told so, to follow the message if it means another answer.
- **A card at the gate**, an approval card or a matching of people's accounts (`linking`), ends only on the person's own answer on it (lina#134). The agent's `todo_close` refuses to end one, from any source, and an empty answer on a matching is refused with `400 not_endable`: its pairs are answered with `lina-core roster answer`. Such a to-do stays on the agent's list of open to-dos at the start of each turn (`LIVE_TODOS` in `crates/lina-core/src/goals/session.rs`).
- **An approval card** ends only on its own `approve` or `reject` (lina#772). The next message leaves it open, whatever it says and whichever card it replies to, and words typed on the card are refused with `400 not_an_option`. Only `approve` grants the call.
- **One card at a time.** A conversation shows one open clarification card at a time; a second is held (`shown_at IS NULL`) and shown when the first ends, its wait starting then.
- **What waits on the person.** A goal's question that went ahead holds nothing, so it is not among what waits on the person (lina#787): its item reads `on_person: false` while `goals.went_ahead` holds for it, a judgement included. It is not in `GET /goals/items?on_person=true`, it is not counted or pushed, and a push already shown for it is closed once. In the whole list it is read with its agent's other open items, and `?agent=<its agent>` holds it; no other row moves. It is still open: its card, the history and the answer route are unchanged, and an answer that replaces the default ends it. An approval card and a matching of accounts never go ahead, so they wait as before.
- **A later answer** that differs from the default ends or reopens the question with the person's answer and reaches the session that went ahead as a new turn. On a goal the decision row of that answer says `corrects the default: <recommendation>` in `why`; without a goal the to-do's `note` says it.
- **Restarts.** A due question is ended once: the core ends only open to-dos, so a pass after a restart finds it done.
- Judgements go ahead like other questions; their other rules stay (held until shown, left out of "all the rest as recommended"). Core-opened to-dos (`limit:`, `stuck:`, `decision:`) carry no wait.

## Questions already answered

A question the person already answered is not asked again (lina#766). The core compares the text up to case, spacing and end punctuation, and the choices as a set:

- `clarify`: the same question in the same conversation, by its key (the same call) or by its text and choices, that the person answered (`ended_by = 'person'`). The call's result is `answered`, their answer, with a note; no card opens and no row of the call's question is written.
- `todo_open`: the same decision with options that the same agent asked on the same goal, or, outside goals, in the same conversation, and the person answered. A to-do outside goals records the conversation it was asked in (`goals.todos.asked_in`); a to-do asked again from another conversation, a to-do the person opened, and a row from before the column have none, and their answers are never given back. The result is the earlier to-do's id with `answered`; no to-do opens.

Never answered from the record: a `todo_open` the agent marks as another decision (`different: true`), a judgement, a question about an act (its yes grants the act only from the card, lina#610), a secret's question, an approval card and a matching of people's accounts. These ask each time. An answer by default (`ended_by = 'core'`) is not the person's answer and does not count; the person's later answer on that card corrects it (lina#112) and counts. When the same question was answered more than once, the latest answer counts. A reworded question is not caught here; the agent's briefing and memory are meant to avoid it.

## An agent that prepares a to-do

A to-do has two fields besides its keeper, the agent that asked (lina#60). Both read on the item as `todo.assignedAgent` and `todo.prepared`, and both are null until written.

- **`assignedAgent`** is the agent that prepares the to-do before the person acts. The asking agent writes it with the `assigned_agent` argument of `todo_open`, on a new to-do, on one asked again and on one merged by `same_as`. The core refuses an id that is not a served agent, and writes nothing when it does. A call that leaves the argument out keeps the stored value; a call that names another agent replaces it. The keeper does not change.
- **`prepared`** is one record of what the assigned agent has done: `line` (one sentence), `results` (the file, or null), `needs` (what still needs the person, or null), `by` (the agent that wrote it) and `at` (seconds since the epoch, from the store's clock). Only the assigned agent writes it, with `todo_prepare`, and only while the to-do is open. The line is one sentence, and it names no task or run by its number and counts no runs or attempts: that is the plan's own bookkeeping, and a sum, a date, a time, a size or an outside reference is not. The core refuses a line that breaks either rule and keeps the earlier record. A new record replaces the earlier one. A reassignment keeps the record, and its `by` says who wrote it.
- **Nothing else moves.** `todo_prepare` raises no message, notice or push, does not mark the goal changed or wake its session, and leaves `shown_at`, `state`, `line` and `auto_at` as they were, so a held to-do stays held and a question that went ahead stays so. It appends one `todo` event, which is how a reader learns of the record.
- **The file.** `file` is `<run id>/<name>`, as after `file:` in `open`. It must be a file of a proven or accepted run of a goal the calling agent keeps, so an agent links only what it can open itself, and it must not be the run's own `RESULT.md`. The item reads it as `{"kind": "desk", "repo", "path"}` once the file is committed to the Desk, and as `{"kind": "artifact", "run", "name"}` before that.
- **An act the person owns.** An act that spends money, reaches people or services outside the person's machines, or cannot be undone is not done for the person: the record names it in `needs`.
- **Lists.** `work_list` also returns the open to-dos assigned to the calling agent that another agent keeps, marked `Kept by <agent>, assigned to you.`. A to-do the agent keeps and assigned to another ends with `Assigned to <agent>.` and, when a record exists, `Prepared: <line>`. The to-do's own text is cut at 180 characters as before; the assignment and the prepared line follow it in up to 180 characters of their own, so a long title, choice list or goal never removes them.

## Held judgements and linked goals

- **Held judgements.** Non-urgent goal `judgement` to-dos stay held (`shown_at IS NULL`, dependent tasks parked) while the goal still has active work, releasing up to the daily ceiling (`todos.ceiling`) at configured times (`todos.times`) or immediately once no other work remains.
- **Linked goals (agent delegation).** Planning a non-`code` task with `agent` atomically opens a linked `goals.goals` row (`task_id`) owned by that agent, posts its card in the taking agent's conversation, sets the parent goal `waiting`, propagates `done`/`stopped` back on commit, and stops linked goals when the parent stops.
- **Completion notice.** When a non-linked goal reaches `done` (or non-owner `stopped` within 24h), the core queues one conversation summary turn linking verified Desk files and reports. A core with a Forge queues it only once every proven or accepted run of the goal has its files committed to the Desk, so the turn never points at a file the Desk lacks; while a commit keeps failing the end is held and the `desk_failing` notice ([storage.md](storage.md)) says the files are not saved yet. An end held past the 24h is told within 24h of the commit that saved its last file (`goals.artifacts.committed_at`), whether a commit failed first or the core was stopped. A core without a Forge has no Desk to wait for and queues the turn at once.

## Run verification (`RESULT.md`)

`verify::drive` (`crates/lina-core/src/goals/verify.rs`) verifies `checking` runs at startup, on `POST /api/lina/node/runs/{run}/end`, and every 10s via guarded `run_check` transitions:

- **`RESULT.md` format.** Required header lines `result` (`done|blocked`), `stands`, and `next`; optional `title`, `artifacts`, and `needs`; followed by a blank line and notes.
- **`result: blocked`** marks the run `unverified` (`cause: <end>: the run says it is blocked[, needs <needs>]`).
- **`TaskKind::Code`.** `blocked` transitions here; `done` waits on Forge checks.
- **`TaskKind::Other`.** The core requires a clean exit with code zero and a readable `RESULT.md` that says `done`. A file named in `artifacts` but missing from the uploads makes the run `rejected`. For automatic verification, store a JSON object such as `{"nonempty_files":["vendors.csv"]}` in the task's `done_when` string. The list must contain at least one file. The report must name each required file, and each must have an upload of more than zero bytes for this run. A pass marks the run `proven` and the task `done` together. Other conditions, including free text and additional JSON fields, require the goal session to review the `unverified` run. A report with no files also requires review.
- **Goal completion.** `goal_set` can end a goal only when every task is done or dropped and every run has a verdict. At least one completed task must have a `proven` or `accepted` run. A delegated task counts through its completed linked goal. The person can still end a goal without a verified result.
- **Forge commit.** `crates/lina-core/src/forge.rs` commits `proven`/`accepted` non-code artifacts to `<goal id>/<name>` on the goal's `area` repo (or `inbox`), storing files above 8 MiB as `lina-large-file 1` pointers ([storage.md](storage.md)). `goals::goal_area` moves files byte-for-byte when a goal changes area.
