import type { GoalItem, Item, Run } from "../api/client";
import { imagesOnly } from "../markdown";
import { dayLabel } from "../time";
import { READING_WORD, SEP, W } from "../words";
import { endable, ownTodo } from "./items";
import { answerLabel, choices, goalAsk, todoTitle } from "./todos";

export type GoalCounts = Pick<GoalItem["goal"], "tasks_verified" | "tasks_planned">;
export const goalCounts = (goal: GoalItem): GoalCounts => ({ tasks_verified: goal.goal.tasks_verified, tasks_planned: goal.goal.tasks_planned });
const OWN_PICTURE = /^(data:image\/|\/(?![/\\]))/;

export function optionOf(option: string): { label: string; picture: string | null } {
  const images = imagesOnly(option);
  return images?.length !== 1 ? { label: option, picture: null } : { label: images[0].alt, picture: OWN_PICTURE.test(images[0].src) ? images[0].src : null };
}

export interface ResultFile { readonly run: string; readonly name: string; }

export function resultFile(item: Item, rows: readonly Item[]): ResultFile | null {
  const tasks = item.kind === "task" ? [item] : item.kind === "goal" ? rows.filter((row) => row.kind === "task" && row.goal_id === item.id) : [];
  let newest: Run | null = null;
  for (const task of tasks) {
    const runs = task.kind === "task" ? task.task.runs : [];
    const last = runs.reduce<Run | null>((later, run) => (!later || run.attempt > later.attempt ? run : later), null);
    if (last?.artifacts.length && (!newest || last.at > newest.at)) newest = last;
  }
  return newest ? { run: newest.run, name: newest.artifacts[0] } : null;
}

export type Mark =
  | { readonly kind: "checkbox"; readonly ticked: boolean }
  | { readonly kind: "question" }
  /** `part`: tasks_verified out of tasks_planned, 0 while either is null. */
  | { readonly kind: "ring"; readonly part: number }
  | { readonly kind: "done" }
  /** A to-do its agent ended with no words of the person's from that turn: the agent's face. */
  | { readonly kind: "agent" }
  | { readonly kind: "task"; readonly step: "not_started" | "going" | "passed" };

export interface CardOption { readonly value: string; readonly label: string; readonly picture: string | null; readonly recommended: boolean }

export interface Card {
  readonly id: string; readonly mark: Mark; readonly title: string; readonly struck: boolean; readonly agent: string;
  readonly status: string; readonly folded: boolean; readonly options: readonly CardOption[]; readonly pictures: boolean;
  readonly rest: boolean; readonly approval: { readonly line: string | null; readonly code: boolean; readonly wraps: boolean } | null; readonly file: ResultFile | null;
}

export interface CardContext { readonly rows: readonly Item[]; readonly names: ReadonlyMap<string, string>; readonly today: string; readonly ticked: boolean }

const closed = (item: Item) => item.state === "done" || item.state === "dropped";

export function cardOf(item: Item, context: CardContext): Card {
  const name = context.names.get(item.agent) ?? "";
  const card: Card = { id: item.id, mark: { kind: "done" }, title: item.title, struck: false, agent: item.agent, status: item.line, folded: false, options: [], pictures: false, rest: false, approval: null, file: null };
  if (item.kind === "task") return { ...card, mark: { kind: "task", step: item.state === "not_started" ? "not_started" : item.state === "done" ? "passed" : "going" } };
  if (item.kind === "goal") {
    if (item.state === "done") return { ...card, struck: true, file: resultFile(item, context.rows) };
    const { tasks_verified: verified, tasks_planned: planned } = goalCounts(item);
    const part = verified !== null && planned ? Math.min(1, verified / planned) : 0;
    const status = item.state === "stuck" ? [W.stuck, item.line].filter(Boolean).join(SEP) : item.state === "not_started" ? READING_WORD.ceiling : item.line;
    return { ...card, mark: { kind: "ring", part }, status };
  }
  if (ownTodo(item)) {
    const done = closed(item);
    const due = item.due === null ? null : item.due === context.today ? W.dueToday : dayLabel(item.due);
    return { ...card, mark: done ? { kind: "done" } : { kind: "checkbox", ticked: context.ticked }, struck: done || context.ticked, status: [due, name].filter(Boolean).join(SEP) };
  }
  const goal = item.goal_id === null ? undefined : context.rows.find((row) => row.id === item.goal_id);
  // A question that went ahead on its recommendation stays a question the person can still answer (lina#709). The gate
  // never goes ahead (lina#112).
  const wentAhead = item.todo.went_ahead && !item.todo.approval;

  if (closed(item) && !wentAhead) {
    if (item.todo.answered_by === "agent" && item.todo.answer_source !== "this_turn") {
      return { ...card, mark: { kind: "agent" }, folded: true, title: todoTitle(item, goal?.title), status: (item.todo.note ?? item.line).replace(/\s+/g, " ").trim() };
    }
    const answer = item.todo.answer === null ? "" : optionOf(answerLabel(item, item.todo.answer)).label.replace(/\s+/g, " ").trim();
    return { ...card, folded: true, struck: !answer, title: todoTitle(item, goal?.title), status: answer };
  }
  const mark: Mark = endable(item) ? { kind: "checkbox", ticked: context.ticked } : { kind: "question" };
  const struck = endable(item) && context.ticked;
  const { approval } = item.todo;
  if (approval) {
    // The core's words for the approval (lina#323), laid out: what is done, what to (the item's own title, else the command
    // as code), and the rest beside the agent.
    const { words } = approval;
    return {
      ...card, mark, struck, title: words.action, status: [name || item.agent, ...words.beside].join(SEP),
      options: choices(item).map((value): CardOption => ({ value, label: answerLabel(item, value), picture: null, recommended: false })),
      approval: { line: words.about ?? null, code: words.command, wraps: words.beside.length > 0 },
    };
  }
  const asked = goalAsk(item), recommend = item.todo.recommend;
  const options = choices(item).map((value): CardOption => ({ value, ...optionOf(answerLabel(item, value)), recommended: value === recommend }));
  // Gone ahead, the card says what was taken and that it was taken by default; another option is the person's correction.
  const taken = wentAhead ? optionOf(answerLabel(item, item.todo.answer ?? recommend ?? "")).label.replace(/\s+/g, " ").trim() : "";
  const canTakeRest = (row: Item) => row.kind === "todo" && row.goal_id !== null && row.goal_id === item.goal_id
    && !closed(row) && (row.on_person || row.todo.went_ahead) && !row.todo.approval && !row.todo.judgement
    && row.todo.options.length > 0 && !!row.todo.recommend;
  return {
    ...card, mark, struck, title: todoTitle(item, goal?.title),
    status: wentAhead ? `${W.byDefault}${SEP}${taken}` : (asked && !item.line) || !goal?.title ? name : goal.title,
    options: [...options.filter((option) => option.recommended), ...options.filter((option) => !option.recommended)],
    pictures: options.every((option) => option.picture !== null),
    rest: canTakeRest(item) && context.rows.some((row) => row.id !== item.id && canTakeRest(row)),
  };
}
