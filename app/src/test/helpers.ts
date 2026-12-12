import { act, fireEvent, render, waitFor, within } from "@testing-library/preact";
import { createElement } from "preact";
import { expect, vi } from "vitest";
import type { AgentTalkEvent, GoalItem, Run, TaskItem, TodoItem } from "../api/client";
import { App } from "../app";
import type { AppLabel } from "../data/http-source";
import type { Source } from "../data/source";
import { Store } from "../data/store";
import { SyntheticSource } from "../data/synthetic-source";
import type { PushHost } from "../push";

export const FAKE_TIMERS: Parameters<typeof vi.useFakeTimers>[0] = { toFake: ["Date", "setInterval", "clearInterval", "setTimeout", "clearTimeout"] };

export function setWide(wide = true): void {
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: wide, media: query, addEventListener() {}, removeEventListener() {} }));
}

export async function openApp<S extends Source = SyntheticSource>(hash = "#/", options: { wide?: boolean; source?: S; waitDetail?: boolean; label?: AppLabel | null; pushHost?: PushHost } = {}) {
  setWide(options.wide ?? true);
  window.history.replaceState(null, "", `/app/${hash}`);
  const source = (options.source ?? new SyntheticSource({ now: Math.floor(Date.now() / 1000) })) as S;
  const store = new Store(source);
  const view = render(createElement(App, { store, label: options.label, pushHost: options.pushHost }));
  await waitFor(() => expect(view.getByTestId("freshness-line").textContent).toBe(""));
  if (options.waitDetail ?? /^#\/(goals|items|cards)\//.test(hash)) {
    await waitFor(() => expect(view.container.querySelector("article.detail")).not.toBeNull());
    await waitFor(() => expect(view.container.querySelector("[data-testid=detail-loading]")).toBeNull());
  }
  return Object.assign(view, { store, source });
}

export async function openFakeApp(hash = "#/talk/ag-1", source: Source = new SyntheticSource({ now: Math.floor(Date.now() / 1000) }), wide = true) {
  setWide(wide);
  window.history.replaceState(null, "", `/app/${hash}`);
  const store = new Store(source);
  const view = render(createElement(App, { store }));
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  await waitFor(() => expect(view.getByTestId("freshness-line").textContent).toBe(""));
  return Object.assign(view, { store, source });
}

export async function settle(ticks = 20): Promise<void> {
  for (let i = 0; i < ticks; i += 1) await Promise.resolve();
}

export function typeText(field: HTMLInputElement | HTMLTextAreaElement, text: string): void {
  field.value = text;
  fireEvent.input(field);
}

export function sendTalk(container: HTMLElement, text: string): void {
  const box = within(container);
  typeText(box.getByRole("textbox", { name: "메시지" }) as HTMLTextAreaElement, text);
  fireEvent.click(box.getByRole("button", { name: "보내기" }));
}

export const talkFrame = (event: string, data: Record<string, unknown> = {}): AgentTalkEvent => ({ event, data }) as AgentTalkEvent;

export function bubbleFrames(session: Record<string, unknown>, id: string, text: string): AgentTalkEvent[] {
  return [talkFrame("message.started", { ...session, message: { id, role: "assistant" } }), talkFrame("assistant.delta", { ...session, message_id: id, delta: text }), talkFrame("assistant.completed", { ...session, message_id: id, content: text })];
}

export function openGate() {
  let open!: () => void;
  const promise = new Promise<void>((resolve) => { open = resolve; });
  return { promise, open };
}

export function makeGoal(fields: Partial<Omit<GoalItem, "goal">> & { goal?: Partial<GoalItem["goal"]> } = {}): GoalItem {
  const id = fields.id ?? "g1";
  const { goal, ...rest } = fields;
  return {
    id, kind: "goal", title: "목표", state: "running", detail: [], since: 0, line: "", agent: "ag", doer: null, on_person: false,
    goal_id: null, task_id: null, conversation_id: `conv-${id}`, due: null,
    ...rest,
    goal: { area: null, purpose: null, direction: "", decided: [], decisions: [], tasks_verified: null, tasks_planned: null, waits: [], ...goal },
  };
}

export function makeRun(fields: Partial<Run> = {}): Run {
  return { run: "r1", attempt: 1, state: "accepted", no_node: false, artifacts: [], node: null, silent_since: null, at: 0, pull_request: null, line: null, ...fields };
}

export function makeTask(fields: Partial<Omit<TaskItem, "task">> & { task?: Partial<TaskItem["task"]> } = {}): TaskItem {
  const { task, ...rest } = fields;
  return {
    id: "k1", kind: "task", title: "작업", state: "running", detail: [], since: 0, line: "", agent: "ag", doer: null, on_person: false,
    goal_id: "g1", task_id: null, conversation_id: null, due: null,
    ...rest,
    task: { n: 1, purpose: null, done_when: "끝남", after: [], runs: [], ...task },
  };
}

export function makeTodo(fields: Partial<Omit<TodoItem, "todo">> & { todo?: Partial<TodoItem["todo"]> } = {}): TodoItem {
  const { todo, ...rest } = fields;
  return {
    id: "t1", kind: "todo", title: "확인 필요", state: "waiting", detail: [], since: 0, line: "", agent: "ag", doer: null, on_person: true,
    goal_id: null, task_id: null, conversation_id: null, due: null,
    ...rest,
    todo: { answer: null, answered_by: null, answer_source: null, judgement: false, material: "", note: null, opened_by: "agent", options: [], reason: "", went_ahead: false, endable: false, assignedAgent: null, prepared: null, ...todo },
  };
}
