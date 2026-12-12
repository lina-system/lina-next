# Cards in the app

> Architecture: [Client-core UX contract](../../ARCHITECTURE.md#client-core-ux-contract)

Visual layout and interaction rules for cards rendered by `lina-app` ([ARCHITECTURE.md](../../ARCHITECTURE.md#client-core-ux-contract)). What agents write into each card slot lives in [library/base/cards-and-questions.md](../../library/base/cards-and-questions.md); this document covers layout and controls handled by the client.

## Card layout

- A card is a full-width row in the chat column with a leading mark, a title, and one status line carrying the agent's avatar. Tapping anywhere on the row opens the card detail view.
- **Marks:**
  - Owner to-do: solid empty circle (checkbox).
  - Question or approval: dashed circle (non-interactive; fills with a check once answered).
  - Active goal: progress ring in the agent's color showing verified tasks over planned tasks from `goals.items` (empty before a plan exists, never an estimate; stuck goals hold their current ring without adding a badge).
  - Completed card: green check with a struck-through title.
  - Report: document mark; the whole row opens the report view.
- Tasks render as rows inside their goal's detail card (not separate chat cards) with three states and no numeric estimate: not started, running, passed.
- The status line shows the `next`, `now`, or `result` line; owner to-dos may also show the due day and keeper agent.
- A completed card displays its artifact name as a strip under a divider; tapping the strip opens the artifact.

## Questions and approvals

- **Single active question.** A chat shows at most one open question card at a time; the next question appears only after the current one ends, and its wait starts then. An open question stays the newest item in the chat.
- **Status line.** Shows the goal title with the agent's avatar, or the agent's name when the question has no goal. `"k of n"` appears beside it when two or more questions wait for the same goal.
- **Options.** Rendered as tap tiles (with images when options carry images). The recommended option appears first in the filled style.
- **An approval in words.** The core turns an approval into words in one place (`crates/lina-core/src/permissions/words.rs`,
  lina#323): what is done (`비밀 정보 공유`), what it is done to (the item's own title, else the command), and what the owner
  judges by (the vault, the addresses, how long a link lasts, the host). It sends them with the to-do (`approval.words`) and
  with an approval in the chat's history. The list of what waits on the owner, the item detail, the glasses and the push
  all show the same line (`words.text`); the chat's card lays the same parts out as title, line and status. No client
  keeps a table of rule codes.
- **Push.** A push for an approval has that line as its title, shown as written. A push for a question has the question
  as its title and its recommended option under it (`추천 · 90일`), so it can be judged from the lock screen.
- **Deterministic completion rules:**
  - Owner to-dos complete by tapping the checkbox, or by a numbered chat reply from an authenticated owner client whose number points into a list sent to the owner.
  - Clarification questions (`clarify`) complete by tapping an option tile, by a chat message sent as a reply to the card, or by a message whose whole text is one of its options by label or number (the card has no inline text field). Any other chat message ends the question's wait: it goes ahead on its recommendation, and the agent reads the message knowing that.
  - Approval-floor cards complete **only** via an explicit approve or reject tap on the card itself; ordinary chat messages never count as approval.
- **One approval, one call.** When the person taps **Approve**, the core saves the answer, the conversation, a digest of the tool name and arguments, and the card summary together. The approval survives a restart and expires 24 hours after the answer. The core checks the current rules on every retry. The approval covers only the same call and summary in that conversation.
  The core records the retry and spends the approval in one transaction before execution. A later turn can reuse the ID of the matching approval card. The core keeps the card and records the retry separately. If the ID belongs to an executed call or the transaction fails, the retry stays blocked and the approval remains available. Once the transaction commits, another attempt needs a new approval even if the core stops before the call finishes.
- **A yes to a question about an act.** A clarification question may name the act it asks about (`act`: a terminal command, or a tool and its target) and the choice that says yes (`yes`). That choice, tapped or typed as a chat reply, grants the act once in that conversation, as an approval card's approve does, so the act runs without a second card. A different command or target follows the rules as before. An act on the approval floor (`crates/lina-core/src/permissions/floor.rs`) never takes this grant: it asks on its own card right before it runs.

  | Ground | Card codes |
  | --- | --- |
  | Direct billed spending | none today |
  | Delivery to other people or public channels | `mail_send`, `secret_upload`, `secret_share`, `data_send` (content of this machine sent to an address: a file, or what the shell puts in the data), `package_publish` (`npm publish` and its kind, `cargo publish`, `twine upload`, `gem push`, `docker push`), `remote_copy` (`scp` or `rsync` to another machine) |
  | Acts a backup cannot undo | `git_force_push`, `git_remote_delete`, `repo_delete`, `cloud_delete` (`aws`, `gcloud`, `gsutil`, `az` or `doctl` deleting), `secret_delete`, `sql_drop`, `sql_truncate`, `sql_delete`, `format_filesystem`, `block_device` |
- **Bulk recommendation.** While two or more non-approval questions with recommendations remain, an `"all the rest as recommended"` control appears under the options and settles each remaining recommended question into its own answered line. Cards without a recommendation and approval-floor cards stay open.
- **Nobody answers.** Every question outside the approval floor and the matching of people's accounts carries a recommendation, and goes ahead on it when nobody answers: in a chat after five minutes from when its card is shown (`LINA_QUESTION_WAIT_SECS`) or at the next message that does not answer it; in a goal's session at once. The card then stays a question: under its title a short label says what was taken and that it was by default (`기본값 · 아침`), and its options stay tappable, the recommended one filled (lina#709). The to-do read says so in `todo.went_ahead`. A goal's question that went ahead is not counted among what waits on the person and is not pushed (lina#787); its card in the chat, and the question on the glasses, stay answerable. A different option tapped later is taken as a correction, and the card then folds to the person's choice. Approval-floor cards and account matching wait for the person. The rule table is in [docs/core/goals.md](../core/goals.md#questions-nobody-answers).

## Kind label

The core attaches the classified request kind's label only where the agent commits ([ARCHITECTURE.md](../../ARCHITECTURE.md#client-core-ux-contract)). The client shows it as received.

- **Place.** At the agent's left edge, directly above the item it belongs to: the reply, the goal card, or the approval-floor card.
- **Shape.** A small pill on one line: the action phrase in short secondary text, on a sunken background with a thin border. It looks the same for every kind, with no icon or color of its own.
- **No picker.** The label is display only. Nothing on it opens a menu or changes the kind.
- **Turns with a label:**
  - "Fix the login bounce": the agent starts work, and `Work on code` sits above its reply.
  - "Move the old backups to the NAS": the agent opens a goal, and `Run operations` sits above the goal card.
  - "Send the draft to the landlord": the agent shows an approval-floor card, and `Write a draft` sits above the card.
  - "Tidy up the downloads": the agent reads it one way and states that reading in one line, and `Tidy up` sits above its reply.
- **Turns without a label:** a plain answer ("What time is the build?"), an explanation, a catch-up, or a discussion.
- **Phrases.** The list of kinds and their phrases is in [lina#522](https://github.com/lina-system/lina/issues/522).

## Examples

Question card:
- Title: Old backups
- Question: Keep the old backups after the move?
- Options: `Delete after a week` (first, filled), `Keep them all`
- Reason: The move copies every backup. The old ones fill most of the disk. A week leaves time to check the copies.
- Answered: Deleting them after a week. The move starts tonight.

Completed card:
- Title: Invoice import
- Result: The month's invoices are in the ledger.
- Artifact: Monthly ledger
