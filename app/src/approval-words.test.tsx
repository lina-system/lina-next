import { cleanup, waitFor, within } from "@testing-library/preact";
import { afterEach, describe, expect, test } from "vitest";
import type { AgentTalkHistory, TodoItem } from "./api/client";
import type { Source } from "./data/source";
import { SyntheticSource } from "./data/synthetic-source";
import { approvalOf } from "./fixtures/approvals";
import { Lens, type LensBridge } from "./glasses/lens";
import { ownTitle } from "./model";
import { openApp } from "./test/helpers";

afterEach(cleanup);

// One approval and the places that show it (lina#323): the list of what waits on the owner, the item detail and the
// glasses read the core's words for it, the same line. The push sends that line too (goals_suite/push.rs, push-sw.test).
describe("one approval, one line on every surface", () => {
  const approval = approvalOf("secret-share"), text = approval.words.text;
  const row = (id: string, goal_id: string | null): TodoItem => ({
    id, kind: "todo", title: "secret_share", state: "not_started", detail: [], since: 0, line: "", agent: "ag-1", doer: null, on_person: true, goal_id, task_id: null, conversation_id: null, due: null,
    todo: { answer: null, answered_by: null, answer_source: null, note: null, opened_by: "agent", judgement: true, went_ahead: false, endable: false, assignedAgent: null, prepared: null, material: "", options: ["approve", "reject"], reason: "", recommend: "", approval },
  });

  test("the list row and the item detail", async () => {
    const src = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
    src.scene.rows.push(row("ap-1", null));
    const list = await openApp("#/todos", { source: src });
    const listed = await waitFor(() => list.getAllByTestId("todo-row").find((r) => r.dataset.id === "ap-1")!);
    expect(listed.querySelector(".title")?.textContent).toBe(text);
    list.unmount();
    const detail = await openApp("#/items/ap-1", { source: src });
    const screen = await waitFor(() => detail.getByTestId("screen-item"));
    expect(within(screen).getByRole("heading", { level: 1 }).textContent).toBe(text);
    expect(screen.textContent).not.toContain("secret_share");
  });

  test("under its goal, the item detail's head names it after the goal in the same words", () => {
    expect(ownTitle(row("ap-2", "g-1"))).toBe(text);
  });

  test("the glasses draw it as the question they can answer", async () => {
    const history: AgentTalkHistory = { agent: "ag-1", session_id: "s", messages: [{ id: "card", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: "ap-1" } }] };
    const source = {
      read: async (name: string) => (name === "settings" ? { kind: "unchanged", at: 0 } : { kind: "data", at: 0, data: name === "agents" ? { agents: [{ id: "ag-1", name: "리나", specialty: "" }] } : { items: [row("ap-1", null)] } }),
      agentTalkHistory: async () => ({ kind: "data", at: 0, data: history }),
      changes: () => ({ close() {} }),
    } as unknown as Source;
    const drawn: { text: string; options: readonly string[] }[] = [];
    const draw = (page: Parameters<LensBridge["rebuildPageContainer"]>[0]) => drawn.push({ text: page.textObject?.[0]?.content ?? "", options: page.listObject?.[0]?.itemContainer?.itemName ?? [] });
    const bridge: LensBridge = { createStartUpPageContainer: async (page) => (draw(page), 0), rebuildPageContainer: async (page) => (draw(page), true), onEvenHubEvent: () => () => {} };
    new Lens(bridge, source, { setTimeout: (handler) => handler(), random: () => 0 }).start();
    await waitFor(() => expect(drawn.at(-1)?.options.length).toBe(2));
    expect(drawn.at(-1)!.text).toBe(text);
  });
});
