import type { AgentTalkHistory, TodoItem } from "../api/client";
import { approvalOf } from "./approvals";

// One chat with every block an agent turn can produce, for the layout checks (docs/design/chat.md): words, a table, code,
// a question open and answered, an approval settled and one waiting, with messages after it (it still docks above the
// composer).
type Msg = AgentTalkHistory["messages"][number];
const MIN = 60;
export const LAYOUT_IDS = { ask: "l-ask", answered: "l-answered", defaulted: "l-defaulted", approved: "l-approved", waiting: "l-waiting", elsewhere: "l-elsewhere" } as const;

const TABLE = "| 백업 | 크기 | 마지막 | 상태 |\n| --- | ---: | --- | --- |\n| 사진 | 412 GB | 오늘 03:10 | 정상 |\n| 문서 | 38 GB | 오늘 03:40 | 정상 |\n| 메일 | 21 GB | 어제 03:20 | 다시 시도 |";
const CODE = "```sh\n$ restic snapshots --latest 3\nID        Time                 Host\n4f1a92c3  2026-12-11 03:10:02  desk\n9b07e5d1  2026-12-11 03:40:11  desk\n```";

const todo = (id: string, agent: string, since: number, title: string, fields: Partial<TodoItem["todo"]>, state: TodoItem["state"] = "waiting"): TodoItem => ({
  id, kind: "todo", title, state, detail: [], since, line: "", agent, doer: null, on_person: state !== "done", goal_id: null, task_id: null, conversation_id: null, due: null,
  todo: { options: [], recommend: "", reason: "", material: "", answer: null, note: null, answered_by: null, answer_source: null, opened_by: "agent", judgement: true, went_ahead: false, endable: false, assignedAgent: null, prepared: null, ...fields },
});

// `other` is a second agent with a newer waiting approval of its own: this chat still docks its own.
export function layoutRows(agent: string, other: string | undefined, now: number): TodoItem[] {
  return [
    ...(other ? [todo(LAYOUT_IDS.elsewhere, other, now - MIN, "secret_delete", { options: ["approve", "reject"], approval: approvalOf("old-key") })] : []),
    todo(LAYOUT_IDS.answered, agent, now - 50 * MIN, "메일 백업은 몇 시에 다시 돌릴까요?", { options: ["오늘 밤", "지금 바로"], recommend: "오늘 밤", answer: "오늘 밤", answered_by: "person", answer_source: "this_turn" }, "done"),
    todo(LAYOUT_IDS.approved, agent, now - 40 * MIN, "secret_share", { options: ["approve", "reject"], answer: "approve", answered_by: "person", approval: approvalOf("backup-key") }, "done"),
    // Nobody answered within the wait, so the core went on with the recommendation (lina#112); still answerable (lina#709).
    todo(LAYOUT_IDS.defaulted, agent, now - 30 * MIN, "알림은 언제 받을까요?", { options: ["아침", "저녁"], recommend: "아침", answer: "아침", answered_by: "core", went_ahead: true }, "done"),
    todo(LAYOUT_IDS.ask, agent, now - 20 * MIN, "오래된 스냅숏은 얼마나 남길까요?", { options: ["30일", "90일", "1년"], recommend: "90일", reason: "90일이면 지난 분기를 되돌릴 수 있어요." }),
    todo(LAYOUT_IDS.waiting, agent, now - 10 * MIN, "mail_send", { options: ["approve", "reject"], approval: approvalOf("family-mail") }),
  ];
}

const used = (call_id: string, tool_name: string, step: NonNullable<Msg["tools"]>[number]["step"], preview: string, ms: number, state: "done" | "failed" = "done") => ({ call_id, tool_name, step, preview, state, ms });
/** What a web search or a page read found, as the core keeps it with the step (lina#686). */
const found = (pages: readonly { title?: string; url: string }[]) => ({ found: { trust: "untrusted" as const, pages: [...pages] } });

const DAY = 86_400;
const EARLIER = [
  ["지난주 백업 용량 정리해 줘요.", `지난주 용량이에요.\n\n${TABLE}\n\n사진이 가장 많이 늘었어요. 이번 달 안에 정리 규칙을 정하면 좋겠어요.`],
  ["복구 연습은 어떻게 해요?", `이 순서로 해요. 원본은 건드리지 않아요.\n\n${CODE}\n\n스냅숏 하나를 임시 폴더에 풀어서 파일 몇 개를 열어 보면 돼요.`],
  ["메일 백업이 왜 느려요?", "첨부 파일이 많은 편지함 두 개가 매번 처음부터 읽혀서 그래요. 증분으로 바꾸면 한 시간 안쪽으로 줄어요. 바꿀 때 첫 번째 실행만 오래 걸려요."],
  ["어제 실패한 것만 다시 보여 줘요.", `실패는 하나예요.\n\n${TABLE}\n\n메일 쪽은 다시 돌리면 될 것 같아요.`],
] as const;

/** The layout chat after several earlier days of words, tables and code: long enough to scroll for a while (scripts/scroll-bench.mjs). */
export function longMessages(agent: string, now: number, user: (id: string, text: string, at: number) => Msg, bot: (id: string, content: string, at: number, ref?: Msg["ref"]) => Msg): Msg[] {
  const earlier = Array.from({ length: 6 }, (_, day) => EARLIER.flatMap(([asked, said], i) => {
    const at = now - (6 - day) * DAY + i * 20 * MIN;
    return [user(`long-${day}-${i}-q-${agent}`, asked, at), bot(`long-${day}-${i}-a-${agent}`, said, at + MIN)];
  })).flat();
  return [...earlier, ...layoutMessages(agent, now, user, bot)];
}

export function layoutMessages(agent: string, now: number, user: (id: string, text: string, at: number) => Msg, bot: (id: string, content: string, at: number, ref?: Msg["ref"]) => Msg): Msg[] {
  const card = (id: string, at: number) => bot(`card-${id}`, "", at, { kind: "item", id });
  const withTools = (message: Msg, tools: NonNullable<Msg["tools"]>): Msg => ({ ...message, tools });
  const committed = (message: Msg, kind_label: string): Msg => ({ ...message, kind_label });
  return [
    user(`layout-1-${agent}`, "백업 상태 알려 줘요.", now - 60 * MIN),
    withTools(bot(`layout-2-${agent}`, `세 개 중 두 개는 정상이에요.\n\n${TABLE}\n\n메일 백업만 어제 실패해서 다시 돌려야 해요.`, now - 59 * MIN), [
      used("l-c1", "read", "reading_a_file", "backups/status.json", 400), used("l-c2", "bash", "running_a_command", "restic check --read-data-subset 1%", 8200), used("l-c3", "bash", "running_a_command", "restic snapshots --host mail", 1300, "failed"),
    ]),
    card(LAYOUT_IDS.answered, now - 50 * MIN),
    committed(withTools(bot(`layout-3-${agent}`, `오늘 밤에 다시 돌릴게요. 최근 스냅숏이에요.\n\n${CODE}`, now - 45 * MIN), [used("l-c4", "bash", "running_a_command", "restic snapshots --latest 3", 900)]), "처리하기"),
    card(LAYOUT_IDS.approved, now - 40 * MIN),
    card(LAYOUT_IDS.defaulted, now - 30 * MIN),
    user(`layout-4-${agent}`, "정리 규칙도 정해 줘요.", now - 21 * MIN),
    card(LAYOUT_IDS.ask, now - 20 * MIN),
    withTools(bot(`layout-5-${agent}`, "결과는 가족 메일로 보낼게요.", now - 11 * MIN), [
      { ...used("l-c5", "web_search", "searching_the_web", "restic 백업 실패 다시 시도", 2400), ...found([{ title: "Troubleshooting - restic documentation", url: "https://restic.readthedocs.io/en/stable/077_troubleshooting.html" }, { title: "Retry a failed backup", url: "https://forum.restic.net/t/retry-a-failed-backup/4120" }, { title: "restic check and prune on a schedule", url: "https://example.com/blog/restic-schedule" }]) },
      { ...used("l-c6", "read", "reading_a_page", "https://restic.net/docs/repos", 1100), ...found([{ url: "https://restic.readthedocs.io/en/stable/045_working_with_repos.html" }]) },
    ]),
    committed(card(LAYOUT_IDS.waiting, now - 10 * MIN), "처리하기"),
    user(`layout-6-${agent}`, "보내기 전에 받는 사람만 다시 알려 줘요.", now - 5 * MIN),
    bot(`layout-7-${agent}`, "가족 메일 한 곳이에요.", now - 4 * MIN),
  ];
}
