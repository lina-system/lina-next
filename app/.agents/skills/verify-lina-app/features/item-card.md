# Item card

Every item of the goals record (a goal, the person's to-do, a question) shows as one card in the chat where it was born: a full-width row with a mark on the left, a large title and one status line, and a question's options as tiles under the row. The card is drawn from the item as the store holds it, so a change of the item redraws the card in place. A report in the chat is the same row (reports.md).

## Platforms

- `web`: shipped: the card in an agent's window under `대화` (lina-app#293).
- `mac`: planned.
- `iphone`: planned.

## Intended behavior

- A history message with a reference to an item (`ref {kind: "item", id}`, empty content) is one card of its own between the bubble groups, never inside a bubble. A reference to a report (`ref {kind: "report"}`) is the report's row, with the message's content (the agent's line on what the person must do) on its status line.
- Row: the card fills the chat column up to 460 px, with a 1 px border and 7 px corners, at the column's left edge. A question or an approval, open or answered, spans the column with 20 px corners; an open approval's two buttons split its width (docs/design/chat.md). Inside, 13 px by 14 px of padding, the mark, 12 px, then a 17 px semibold title with one 14 px status line under it that starts with the agent's face at 18 px. A tap on the title opens the item's detail in the agent's sidebar, at `#/talk/<agent>/items/<id>` (sidebar.md). No chevron.
- Marks: the person's to-do with no options has a 26 px round checkbox with a 2 px solid border, the only mark that is a control. A question (a to-do with options) has a dashed circle of the checkbox's size, which is not a control and takes no focus. A goal has a 28 px ring, 4 px thick, in the agent's colour. A done goal or to-do and an answered question have the green check of the checkbox's size; a done card's title is struck through.
- Ring: its filled part is the goal's `tasks_verified` out of `tasks_planned`; empty while the two are null (before a plan) and for a goal that has not started. A stuck goal keeps its ring where it stands and its status line reads `문제 생김 · <how it is being handled>`; no badge. No number stands beside the ring.
- Checkbox: a tap shows the tick at once (the title struck). 2.5 s later the answer `{text: ""}` goes to `POST /goals/items/<id>/answer` and the to-do is done; nothing reopens it. A second tap within the 2.5 s takes the tick back and nothing is sent. A refusal takes the tick back and shows the core's one-line error on the card.
- Question: the question's sentence is the title, on up to two lines; the status line reads the goal's title, or the agent's name when the question belongs to no goal. In a chat the options are round chips under the row, 8 px apart, wrapping as they need (lina#668); when every option is a picture (`![label](address)`) they are tiles two in a row, 10 px apart, the picture at 4:3 above the label. The recommended option is first and filled, with a star in a chat and no word; with no recommendation the order is the item's and none is filled. A tap on a tile sends `{option}` with the option as the item holds it.
- An approval's to-do (`todo.approval`) never shows its own title or its codes (lina#278): the title is the rule's label, else the target; with a label the line under it is the secret's title or else the command, whole. The status line is the agent's name, then a secret's vault and, for a share, the addresses, `<time> 유효` and `한 번만 열림`. Its tiles are `거절` then `승인`, none filled, and a tap sends `reject` or `approve` (`tests/approval-todo.spec.ts`).
- `나머지는 추천대로` appears when at least two open questions on the same goal can take their recommendations. It sends `{rest: "as_recommended"}`. Open questions that went ahead still count. Approvals, judgements and questions without recommendations stay open and do not count.
- The card has no answer field. A line typed in the chat is posted on the talk path as always; the core takes it as the open question's answer, and the turn ends with no reply bubble and no error: the question's card folds.
- An answered question folds in place to one line at 15 px with the green check: the agent's answered line, else `<question> · <answer>` (a picture answer by its label).
- A question its agent ended on the person's earlier word or on evidence (`answer_source` `earlier` or `evidence`) folds to `<question> · <the agent's line>` with the agent's face in place of the check (lina-app#477); one ended with the person's words of that turn folds with the check and their words.
- A done card with a result file shows the file's name in a strip under a 1 px divider; a tap on the strip opens the file in the agent's sidebar (`#/talk/<agent>/runs/<run>/<name>`), never the card's detail.
- The person's to-do's status line reads its due day (`오늘`, `12월 5일`) and the keeper agent. No card shows an elapsed time, a worker or a count on its face; the reason behind a question is not on its face.

## Sub-features

- `card-row` the row's frame, title, status line and the tap that opens the detail
- `card-marks` checkbox, the question's dashed circle, the ring and the green check
- `card-tick` the checkbox's 2.5 s pause, its take-back and the answer it sends
- `card-question` tiles, pictures, the recommended tile, the rest control and the typed answer
- `card-folded` an answered question as one line
- `card-file` a done card's file strip

## How to get to it (user POV)

- 대화 → an agent → its window: the cards the agent posted among its messages.
- Address `/app/#/talk/<agent>`.

## Driving it with verify.mjs

Preconditions:

- `verify.mjs doctor` reports `"healthy": true` for this run.
- The page is `/app/?source=synthetic&cards=demo#/talk/ag-1`. The first agent's window holds, among its messages, a card for each of: `G6` (not started, no plan), `G7` (running, 1 of 3 tasks verified), `G8` (stuck, 1 of 3), `G9` (done, 3 of 3, its task's run left `이사 체크리스트.pdf`), the person's to-do `c-todo` `세탁소 옷 찾기` (no options), `c-ask-1` (text options, recommends `가족만`, under `G7`), `c-ask-2` (picture options `바다` and `산`, recommends `바다`, under `G7`), `c-ask-3` (no goal, no recommendation), and a report row for `rep_5e1f0a7c2b90` with the line `읽어만 보시면 돼요.`.

- **Row.** Run `node .agents/skills/verify-lina-app/scripts/verify.mjs drive item-card`. The `c-todo` card is `min(460, column)` px wide (460 at 1280, 358 at 390), `1px solid`, 7 px corners; its row's padding `13px 14px`, 12 px from the mark to the title; the title `17px 600`; the status line 14 px with an 18×18 face first.
- **Marks.** The checkbox is a 26×26 button, `2px solid`, round; `c-ask-1`'s mark is a 26×26 `2px dashed` element that is no button and takes no focus; `G6`'s ring is 28×28 with no filled part, `G7`'s and `G8`'s are one third filled, 4 px, in the agent's face colour; `G8`'s status line starts `문제 생김 · `; `G9` has the check (26 px), a struck title and the strip `이사 체크리스트.pdf` under a `1px solid` divider. No goal's card shows a digit, no card a chevron or a time.
- **Questions.** `c-ask-1`'s options are round chips in a row, 8 px apart: `가족만` (filled, with a star), `친구까지`, `링크 받은 사람 모두` (docs/design/chat.md, Parts, lina#668); `c-ask-2`'s `바다` (filled) and `산` stand in one row 10 px apart, each picture 4:3 above its label; `c-ask-3`'s `화요일 오전`, `목요일 오후`, none filled. `나머지는 추천대로` is under `c-ask-1` and `c-ask-2` only. Status lines: `c-todo` `<due day> · <keeper>`, `c-ask-1` `가족 사진첩 정리`, `c-ask-3` the agent's name. No card holds a text field.
- **Tick, take back.** Tap `세탁소 옷 찾기 완료로 표시`: pressed and the title struck at once. Tap it again 0.8 s later; 3.5 s on, `window.__linaScene` still has `c-todo` waiting with no answer.
- **Tick, leave.** Tap it again: at 1.8 s the record is still waiting; then it is done with the answer `""` from the person, the mark is the check (no button), the title struck, the same card node; a second later it is still done.
- **Tile.** Tap `친구까지`: the record's answer is `친구까지` and the card folds in place to `가족 앨범을 누구까지 볼 수 있게 할까요? · 친구까지` at 15 px with the check; `c-ask-2` loses `나머지는 추천대로`.
- **Typed answer.** Type `화요일 오전이 좋아요` in `메시지` and press Enter: `c-ask-3` is answered with that text and folds; no `write-error`, no `답을 받지 못함`.
- **Picture tile.** Tap `산`: the answer is the `![산](…)` option and the card folds to `… · 산`.
- **Taps.** A tap on `G7`'s title opens `#/talk/ag-1/items/G7` in the sidebar, and the browser's back closes it; the strip `이사 체크리스트.pdf` opens the file `#/talk/ag-1/runs/<run>/이사 체크리스트.pdf`; the report row (an `a`, a 26 px document mark, the title `차트, 흐름도, 확인 기록까지`, the face and `읽어만 보시면 돼요.`) opens `#/talk/ag-1/reports/rep_5e1f0a7c2b90`.
- **Rest.** On a fresh load tap `나머지는 추천대로` under `c-ask-1`: `c-ask-1` is answered `가족만`, `c-ask-2` the `![바다](…)` option, both fold. `c-ask-3` has no recommendation and keeps both options enabled. No bulk button remains.
- **Proof.** `verify-runs/$VERIFY_RUN_ID/evidence/item-card/item-card-1280.{png,aria.yml,json}` and `item-card-390.{png,aria.yml,json}`.

## Gotchas

- Without `&cards=demo` the scene has no card rows and the first agent's window shows only bubbles.
- The tick's answer waits 2.5 s of real time; a drive that reads the record sooner sees it still waiting.
- Answered cards stay answered only until the page reloads: a load starts the scene again.
- The chat scrolls inside its own box, so a full-page screenshot shows only the window's end; scroll a card into view before clicking at a point on it.

## Not goals

- An item shown as a row in a list with the same mark; the mark is ready for it, the lists are other issues'.
- A task as a card in the chat: a task is a step inside its goal.
- Showing the person's typed answer as a kept message after a reload.
