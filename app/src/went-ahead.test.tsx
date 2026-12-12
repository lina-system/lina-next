import { cleanup, waitFor, within } from "@testing-library/preact";
import { afterEach, describe, expect, test, vi } from "vitest";
import type { AgentTalkHistory, TodoItem } from "./api/client";
import { SyntheticSource } from "./data/synthetic-source";
import { approvalOf } from "./fixtures/approvals";
import { conversationOf } from "./glasses/conversation";
import { cardOf } from "./model/card";
import { openTodos } from "./model/todos";
import { openApp } from "./test/helpers";
import { SEP, W } from "./words";

afterEach(cleanup);

// A question nobody answered went ahead on its recommendation (lina#112); its card says so and stays answerable, and
// another option is the person's correction (lina#709).
const question = (fields: Omit<Partial<TodoItem>, "todo"> & { todo?: Partial<TodoItem["todo"]> } = {}): TodoItem => {
  const { todo, ...rest } = fields;
  return {
    id: "q-1", kind: "todo", title: "회의는 무슨 요일에 할까요?", state: "waiting", detail: [], since: 0, line: "", agent: "ag-1", doer: null, on_person: true,
    goal_id: null, task_id: null, conversation_id: null, due: null, ...rest,
    todo: { options: ["월요일", "금요일"], recommend: "금요일", reason: "", material: "", answer: null, note: null, answered_by: null, answer_source: null, opened_by: "agent", judgement: false, went_ahead: false, endable: false, assignedAgent: null, prepared: null, ...todo },
  };
};
// Ended by the core in a conversation: done, with the recommendation as its answer.
const endedByDefault = (fields: Omit<Partial<TodoItem>, "todo"> = {}) => question({ state: "done", on_person: false, ...fields, todo: { answer: "금요일", answered_by: "core", went_ahead: true } });
const context = { rows: [], names: new Map([["ag-1", "리나"]]), today: "2026-12-12", ticked: false };
const tiles = (card: ReturnType<typeof cardOf>) => card.options.map((option) => option.label);

describe("a card that went ahead on its recommendation", () => {
  test("ended by the core in a conversation, it shows what was taken by default and keeps its options", () => {
    const card = cardOf(endedByDefault(), context);
    expect([card.folded, card.status, tiles(card), card.mark.kind]).toEqual([false, `${W.byDefault}${SEP}금요일`, ["금요일", "월요일"], "question"]);
  });

  test("gone ahead in its goal's session, still open, it says the same", () => {
    const card = cardOf(question({ goal_id: "g-1", todo: { went_ahead: true } }), context);
    expect([card.folded, card.status, tiles(card)]).toEqual([false, `${W.byDefault}${SEP}금요일`, ["금요일", "월요일"]]);
  });

  test("gone ahead in its goal's session with another question of that goal, it still answers the rest as recommended", () => {
    const first = question({ goal_id: "g-1", todo: { went_ahead: true } }), second = question({ id: "q-2", goal_id: "g-1", todo: { went_ahead: true } });
    expect(cardOf(first, { ...context, rows: [first, second] }).rest).toBe(true);
    expect(cardOf(endedByDefault({ goal_id: "g-1" }), { ...context, rows: [first, second] }).rest).toBe(false);
  });

  test("only another question that can take a recommendation enables the bulk answer", () => {
    const first = question({ goal_id: "g-1", on_person: false, todo: { went_ahead: true } });
    const others = [
      question({ id: "plain", goal_id: "g-1", todo: { recommend: undefined } }),
      question({ id: "gate", goal_id: "g-1", todo: { options: ["approve", "reject"], recommend: undefined, approval: approvalOf("secret-share") } }),
      question({ id: "held", goal_id: "g-1", on_person: false, todo: { judgement: true } }),
      question({ id: "shown", goal_id: "g-1", todo: { judgement: true } }),
      question({ id: "elsewhere", goal_id: "g-2" }),
      endedByDefault({ id: "ended", goal_id: "g-1" }),
    ];
    const rows = [first, ...others];
    expect(rows.filter((row) => cardOf(row, { ...context, rows }).rest)).toEqual([]);
    rows.push(question({ id: "second", goal_id: "g-1" }));
    expect(rows.filter((row) => cardOf(row, { ...context, rows }).rest).map((row) => row.id)).toEqual([first.id, "second"]);
  });

  test("answered by the person, or never gone ahead, it does not", () => {
    expect(cardOf(question({ state: "done", on_person: false, todo: { answer: "월요일", answered_by: "person" } }), context)).toMatchObject({ folded: true, status: "월요일" });
    expect(cardOf(question(), context).status).not.toContain(W.byDefault);
  });

  test("an approval card never shows it, whatever the read says", () => {
    const approval = question({ title: "secret_share", todo: { options: ["approve", "reject"], recommend: "", approval: approvalOf("secret-share"), went_ahead: true } });
    const card = cardOf(approval, context);
    expect(card.approval).not.toBeNull();
    expect(card.status).not.toContain(W.byDefault);
    expect(cardOf({ ...approval, state: "done", on_person: false, todo: { ...approval.todo, answer: "approve", answered_by: "core" } }, context).folded).toBe(true);
  });

  test("in the chat it is drawn as its card, another option sends the correction, and the card then shows the person's choice", async () => {
    const src = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
    const row = endedByDefault();
    src.scene.rows.push(row);
    const asked = { options: ["월요일", "금요일"], recommend: "금요일", state: "answered" as const, answer: "금요일", answered_by: null, answered_at: 2 };
    const history: AgentTalkHistory = { agent: "ag-1", session_id: "s", messages: [
      { id: "c1", role: "clarify", content: row.title, timestamp: 1, question: asked },
      { id: "m1", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: row.id } },
    ] };
    vi.spyOn(src, "agentTalkHistory").mockResolvedValue({ kind: "data", data: history, at: 1 });
    const answer = vi.spyOn(src, "answer");
    const v = await openApp("#/talk/ag-1", { source: src });
    const card = await waitFor(() => within(v.getByTestId("agent-talk")).getByTestId("item-card"));
    expect(card.classList.contains("is-folded")).toBe(false);
    expect(card.querySelector(".item-card-status .one-line")?.textContent).toBe(`${W.byDefault}${SEP}금요일`);
    const monday = within(card).getByRole("button", { name: "월요일" }) as HTMLButtonElement;
    expect(monday.disabled).toBe(false);
    monday.click();
    await waitFor(() => expect(answer).toHaveBeenCalledWith(row.id, { option: "월요일" }));
    const folded = await waitFor(() => {
      const each = within(v.getByTestId("agent-talk")).getByTestId("item-card");
      expect(each.classList.contains("is-folded")).toBe(true);
      return each;
    });
    expect(folded.getAttribute("aria-label")).toBe(`${row.title}${SEP}월요일`);
  }, 20_000);

  // The core no longer counts a goal's question that went ahead among what waits on the person: it reads on_person false
  // while it is still open. It leaves the list of what waits and its count, and its card in the chat is as before.
  test("gone ahead in its goal's session, it leaves what waits on the person, and its card in the chat still takes the correction", async () => {
    const src = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
    const waiting = openTodos(src.scene.rows).length;
    const row = question({ id: "q-went", goal_id: "G1", on_person: false, todo: { went_ahead: true } });
    src.scene.rows.push(row);
    expect(openTodos(src.scene.rows)).toHaveLength(waiting);
    const history: AgentTalkHistory = { agent: "ag-1", session_id: "s", messages: [{ id: "m1", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: row.id } }] };
    vi.spyOn(src, "agentTalkHistory").mockResolvedValue({ kind: "data", data: history, at: 1 });
    const answer = vi.spyOn(src, "answer");
    const v = await openApp("#/talk/ag-1", { source: src });
    expect(within(v.getByTestId("nav-todos")).getByTestId("nav-count").textContent).toBe(String(waiting));
    const card = await waitFor(() => within(v.getByTestId("agent-talk")).getByTestId("item-card"));
    expect(card.classList.contains("is-folded")).toBe(false);
    expect(card.querySelector(".item-card-status .one-line")?.textContent).toBe(`${W.byDefault}${SEP}금요일`);
    (within(card).getByRole("button", { name: "월요일" }) as HTMLButtonElement).click();
    await waitFor(() => expect(answer).toHaveBeenCalledWith(row.id, { option: "월요일" }));
    const folded = await waitFor(() => {
      const each = within(v.getByTestId("agent-talk")).getByTestId("item-card");
      expect(each.classList.contains("is-folded")).toBe(true);
      return each;
    });
    expect(folded.getAttribute("aria-label")).toBe(`${row.title}${SEP}월요일`);
    expect(openTodos(src.scene.rows)).toHaveLength(waiting);
  }, 20_000);

  test("two that went ahead in one goal are both answered by the rest as recommended, as the core does", async () => {
    const src = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
    const first = question({ id: "q-a", goal_id: "G1", on_person: false, todo: { went_ahead: true } }), second = question({ id: "q-b", goal_id: "G1", on_person: false, todo: { went_ahead: true } });
    const separate = [
      question({ id: "q-c", goal_id: "G1", todo: { judgement: true } }),
      question({ id: "q-d", goal_id: "G1", todo: { recommend: undefined } }),
      question({ id: "q-e", goal_id: "G1", todo: { options: ["approve", "reject"], recommend: undefined, approval: approvalOf("secret-share") } }),
      question({ id: "q-f", goal_id: "G2" }),
    ];
    src.scene.rows.push(first, second, ...separate);
    expect((await src.answer("q-a", { rest: "as_recommended" })).ok).toBe(true);
    for (const row of separate) expect([row.state, row.todo.answer]).toEqual(["waiting", null]);
    expect([first, second].map((row) => [row.state, row.todo.answer, row.todo.answered_by])).toEqual([["done", "금요일", "person"], ["done", "금요일", "person"]]);
  });

  test("a refused bulk answer leaves both cards open for another choice", async () => {
    const source = new SyntheticSource({ cards: true });
    vi.spyOn(source, "answer").mockResolvedValueOnce({ ok: false, status: 400, code: "no_recommendation", detail: "the to-do has no recommendation" });
    const view = await openApp("#/talk/ag-1", { source });
    const chat = within(view.getByTestId("agent-talk"));
    const buttons = await chat.findAllByRole("button", { name: W.restAsRecommended });
    expect(buttons).toHaveLength(2);
    buttons[0].click();
    await chat.findByText(W.saveFailed);
    expect(chat.getAllByRole("button", { name: W.restAsRecommended })).toHaveLength(2);
    for (const name of ["가족만", "바다"]) expect(chat.getByRole("button", { name }).hasAttribute("disabled")).toBe(false);
  });

  test("on the glasses it is still the question to answer, though it no longer waits on the person", () => {
    const history: AgentTalkHistory = { agent: "ag-1", session_id: "s", messages: [{ id: "m1", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: "q-went" } }] };
    const went = question({ id: "q-went", goal_id: "G1", on_person: false, todo: { went_ahead: true } });
    expect(conversationOf(history, [went]).question).toEqual({ id: "q-went", title: went.title, options: ["월요일", "금요일"], labels: ["월요일", "금요일"] });
    // One that waits is asked as before; one that neither waits nor went ahead, an approval, and a closed one are not.
    expect(conversationOf(history, [question({ id: "q-went" })]).question?.id).toBe("q-went");
    const approval = question({ id: "q-went", on_person: false, title: "secret_share", todo: { options: ["approve", "reject"], recommend: "", approval: approvalOf("secret-share"), went_ahead: true } });
    for (const not of [question({ id: "q-went", on_person: false }), approval, endedByDefault({ id: "q-went" })]) expect(conversationOf(history, [not]).question).toBeNull();
  });
});
