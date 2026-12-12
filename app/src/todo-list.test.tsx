import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/preact";
import { type Approval, approvalOf } from "./fixtures/approvals";
import { afterEach, describe, expect, test, vi } from "vitest";
import type { GoalItem, TodoItem } from "./api/client";
import { App } from "./app";
import { routesFor } from "./data/live";
import { nowSeconds } from "./data/source";
import { Store } from "./data/store";
import type { StoredCopy, StoredSnapshot } from "./data/stored";
import { SyntheticSource } from "./data/synthetic-source";
import { REPORT_IDS } from "./fixtures/reports";
import { buildModel } from "./model";
import { cardOf } from "./model/card";
import { reopenable } from "./model/items";
import { story } from "./model/story";
import { dayLabel } from "./time";
import { openApp, setWide, typeText } from "./test/helpers";
import { Actions } from "./ui/actions";
import { READING_WORD, SEP, STATE_WORD, W } from "./words";

afterEach(async () => {
  await act(async () => cleanup());
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

const todoOf = (source: SyntheticSource, id: string) => source.scene.rows.find((e): e is TodoItem => e.id === id && e.kind === "todo")!;

describe("todo list, grouping, quick add, finished paging and kept cards", () => {
  test.each(["#/home", "#/todos"])("%s shows to-do list and keeps opened goal beside it", async (hash) => {
    const view = await openApp(hash);
    expect(view.queryByTestId("screen-running")).toBeNull();
    const list = view.getByTestId("screen-todos");
    fireEvent.click(within(list).getAllByTestId("goal-row")[0].querySelector("button")!);
    await waitFor(() => expect(view.getByTestId("todo-panel")).toBeTruthy());
    expect(view.getByTestId("screen-todos")).toBeTruthy();
    expect(view.queryByTestId("screen-running")).toBeNull();
  });

  test("finished task omits duration and finished list pages by limit across invalidations", async () => {
    const view = await openApp("#/items/k-105");
    const card = await waitFor(() => view.getByTestId("screen-item"));
    const state = within(card).getAllByTestId("state")[0];
    expect(state.textContent).toBe(STATE_WORD.done);
    expect(state.parentElement?.textContent).not.toContain("소요");
    view.unmount();

    const store = new Store(new SyntheticSource({ manyFinished: true }));
    await store.refresh();
    const page = () => store.final()?.items.length ?? 0;
    const finished = () => buildModel(store.input(), nowSeconds()).todoList.finished;
    expect(page()).toBe(50);
    expect(finished().more).toBe(true);
    expect(finished().rows.some((r) => r.item.kind !== "todo")).toBe(false);
    expect(await store.readMoreFinal()).toBe(true);
    expect(page()).toBeGreaterThan(50);
    expect(finished().more).toBe(false);
    const shown = finished().rows.length;
    await store.invalidate(routesFor([{ source: "goals", kind: "answered", id: "T2", at: 1 }], store));
    expect(finished().rows).toHaveLength(shown);
    expect(page()).toBeGreaterThan(50);
  });

  test("groups person to-dos (today, week, later) and agents' open goals under headings", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date(2026, 11, 2, 12));
    const view = await openApp("#/todos", { source: new SyntheticSource({ todoList: true }) });
    const list = view.getByTestId("screen-todos");
    expect(within(list).getByTestId("todo-quick-add").querySelector("input[type=text]")).not.toBeNull();
    expect([...list.querySelectorAll("[data-testid^=todo-group-]")].map((g) => g.getAttribute("data-testid"))).toEqual(["todo-group-today", "todo-group-week", "todo-group-later"]);
    const ids = (g: string) => [...within(list).getByTestId(g).querySelectorAll("[data-testid=todo-row]")].map((r) => r.getAttribute("data-id"));
    expect(ids("todo-group-today")).toEqual(["T14", "T2", "G3-ask", "T12", "k-102-ask"]);
    expect(ids("todo-group-week")).toEqual(["T3"]);
    expect(ids("todo-group-later")).toEqual(["T9", "T15"]);
    expect(within(list).getAllByTestId("todo-agent").map((s) => [s.getAttribute("data-agent"), [...s.querySelectorAll("[data-testid=goal-row]")].map((r) => r.getAttribute("data-id"))])).toEqual([
      ["ag-1", ["G1"]], ["ag-2", ["G2", "G5", "G12"]], ["ag-3", ["G3", "G10", "G11", "G6"]],
    ]);
  });

  test("panel detail shows task reports, finished item cards survive pagination & kept-copy reload, and question row opens chat card", async () => {
    const vRep = await openApp("#/todos?detail=k-101", { source: new SyntheticSource({ delegatedTodos: true, reports: true }) });
    const pRep = await waitFor(() => vRep.getByTestId("todo-panel"));
    await waitFor(() => expect(within(pRep).getByTestId("screen-item")).not.toBeNull());
    expect(within(pRep).getAllByTestId("state")[0].textContent).toBe(STATE_WORD.done);
    const boxRep = await waitFor(() => within(pRep).getByTestId("card-reports"));
    await waitFor(() => expect(within(boxRep).getByTestId("report-card").getAttribute("data-report")).toBe(REPORT_IDS.long));
    vRep.unmount();

    for (const wide of [true, false]) {
      const vOpt = await openApp("#/todos", { source: new SyntheticSource({ todoList: true }), wide });
      const row = await waitFor(() => vOpt.getAllByTestId("todo-row").find((e) => e.dataset.id === "T2")!);
      fireEvent.click(row.querySelector(".row-button")!);
      await waitFor(() => expect(window.location.hash).toMatch(/^#\/todos\?chat=ag-\d&card=T2$/));
      const card = await waitFor(() => vOpt.container.querySelector<HTMLElement>("[data-testid=item-card][data-item=T2]")!);
      await waitFor(() => expect(card.classList.contains("is-marked")).toBe(true));
      expect([...card.querySelectorAll(".item-card-tile")].map((t) => t.textContent)).toEqual(["금요일 오후", "월요일 오전"]);
      vOpt.unmount();
    }

    let snapshot: StoredSnapshot | null = null;
    const stored: StoredCopy = { load: () => snapshot, save(next) { snapshot = next; }, clear() { snapshot = null; } };
    class ChatWithDoneTask extends SyntheticSource {
      override async agentTalkHistory(agent: string) {
        const res = await super.agentTalkHistory(agent);
        if (res.kind === "data" && !res.data.messages.some((m) => m.ref?.kind === "item" && m.ref.id === "k-204")) res.data.messages.push({ id: "card-k-204", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: "k-204" } });
        return res;
      }
    }
    const srcDone = new ChatWithDoneTask({ cards: true, manyFinished: true });
    expect((await srcDone.answer("c-ask-1", { option: "가족만" })).ok).toBe(true);
    setWide(true);
    window.history.replaceState(null, "", "/app/#/todos?chat=ag-1");
    const vKeep = render(<App store={new Store(srcDone, { stored })} />);
    await waitFor(() => expect(vKeep.getByTestId("freshness-line").textContent).toBe(""));
    const drawnCard = (v: ReturnType<typeof render>, id: string) => v.container.querySelector(`[data-testid=item-card][data-item=${id}]`);
    await waitFor(() => { expect(drawnCard(vKeep, "c-ask-1")?.textContent).toContain("가족만"); expect(drawnCard(vKeep, "k-204")?.textContent).toContain("체크리스트 쓰기"); });
    (await waitFor(() => vKeep.getByTestId("todo-finished-toggle"))).click();
    (await waitFor(() => within(vKeep.getByTestId("todo-finished")).getByText("더 보기"))).click();
    await waitFor(() => expect(vKeep.queryByText("더 보기")).toBeNull());
    await waitFor(() => { expect(drawnCard(vKeep, "c-ask-1")?.textContent).toContain("가족만"); expect(drawnCard(vKeep, "k-204")?.textContent).toContain("체크리스트 쓰기"); expect(drawnCard(vKeep, "G9")).not.toBeNull(); });
    vKeep.unmount();

    const vRel = render(<App store={new Store(new ChatWithDoneTask({ scene: srcDone.scene, cards: true, manyFinished: true, live: "down" }), { stored })} />);
    await waitFor(() => { expect(drawnCard(vRel, "c-ask-1")?.textContent).toContain("가족만"); expect(drawnCard(vRel, "k-204")?.textContent).toContain("체크리스트 쓰기"); });
  });

  test("refused tick shows inline error, and quick-add routes by default agent vs @mention and restores only on failure", async () => {
    const srcTick = new SyntheticSource({ todoList: true });
    vi.spyOn(srcTick, "answer").mockResolvedValue({ ok: false, status: 409, detail: "refused" });
    const vTick = await openApp("#/todos", { source: srcTick });
    const rowTick = await waitFor(() => vTick.getAllByTestId("todo-row").find((e) => e.querySelector(".item-card-mark.is-checkbox"))!);
    (rowTick.querySelector(".item-card-mark.is-checkbox") as HTMLButtonElement).click();
    await waitFor(() => expect(within(rowTick).getByTestId("write-error").textContent).not.toBe(""), { timeout: 5000 });
    expect(rowTick.querySelector(".item-card-mark.is-checkbox")?.getAttribute("aria-pressed")).toBe("false");
    vTick.unmount();

    class Recording extends SyntheticSource {
      readonly bodies: Parameters<SyntheticSource["addItem"]>[0][] = [];
      override async addItem(b: Parameters<SyntheticSource["addItem"]>[0]) { this.bodies.push(b); return super.addItem(b); }
    }
    const rec = new Recording({ todoList: true });
    const second = rec.scene.agents.agents[1];
    Object.assign(rec.scene.settings, { linaAgent: second.id });
    const vQa = await openApp("#/todos", { source: rec });
    const form = () => vQa.getByTestId("todo-quick-add");
    const field = () => within(form()).getByRole("textbox", { name: "할 일" }) as HTMLInputElement;
    const dueField = () => within(form()).getByLabelText(W.due) as HTMLInputElement;
    const save = () => fireEvent.click(within(form()).getByRole("button", { name: "저장" }));
    const rowOf = (t: string) => vQa.getAllByTestId("todo-row").find((e) => e.querySelector(".title")?.textContent === t);

    typeText(field(), "우유 사기");
    save();
    const plain = await waitFor(() => { const r = rowOf("우유 사기"); if (!r) throw new Error("wait"); return r; });
    expect(rec.bodies[0]).toEqual({ text: "우유 사기", due: null });
    fireEvent.click(plain.querySelector(".row-button") as HTMLElement);
    expect(within(plain).getByText(W.kept(second.name))).toBeTruthy();
    await waitFor(() => expect(field().value).toBe(""));

    typeText(field(), `@${second.name} 빵 사기`);
    save();
    const named = await waitFor(() => { const r = rowOf("빵 사기"); if (!r) throw new Error("wait"); return r; });
    expect(rec.bodies[1]).toEqual({ agent: second.id, text: "빵 사기", due: null });
    expect(named.querySelector(".title")?.textContent).toBe("빵 사기");

    const mention = `@${second.name} 우유 다시`;
    vi.spyOn(rec, "addItem").mockResolvedValueOnce({ ok: false, status: 400, detail: "refused" });
    typeText(field(), mention);
    save();
    await waitFor(() => expect(field().value).toBe(mention));
    expect(within(form()).getByTestId("write-error").textContent).not.toBe("");

    let finish: (r: { ok: false; status: number; detail: string }) => void = () => {};
    vi.spyOn(rec, "addItem").mockImplementationOnce(() => new Promise((r) => (finish = r)));
    typeText(field(), "첫째 항목");
    fireEvent.input(dueField(), { target: { value: "2026-12-20" } });
    save();
    typeText(field(), "둘째 항목");
    finish({ ok: false, status: 400, detail: "refused" });
    await waitFor(() => expect(field().value).toBe("둘째 항목"));
    expect(dueField().value).toBe("");

    vi.spyOn(rec, "addItem").mockImplementationOnce(() => new Promise((r) => (finish = r)));
    typeText(field(), "날짜만 바꾼 줄");
    fireEvent.input(dueField(), { target: { value: "2026-12-01" } });
    save();
    fireEvent.input(dueField(), { target: { value: "2026-12-25" } });
    finish({ ok: false, status: 400, detail: "refused" });
    await waitFor(() => expect(dueField().value).toBe("2026-12-25"));
    expect(field().value).toBe("");
  });
});

describe("endable checkboxes, reopen, approvals, agent order, held goals and decision origins", () => {
  test("agent-opened no-choice to-do & ended-goal to-do follow todo.endable; choice/open-goal stay dashed", async () => {
    const srcT9 = new SyntheticSource({ todoList: true });
    todoOf(srcT9, "T9").todo.opened_by = "agent";
    const answerSpy = vi.spyOn(srcT9, "answer");
    for (const wide of [true, false]) {
      const s = new SyntheticSource({ todoList: true });
      todoOf(s, "T9").todo.opened_by = "agent";
      const d = await openApp("#/items/T9", { source: s, wide });
      const detail = await waitFor(() => d.container.querySelector("article[data-testid=screen-item]") as HTMLElement);
      await waitFor(() => expect(within(detail).getByTestId("item-keeper")).toBeTruthy());
      expect(detail.textContent).not.toContain("결정 필요");
      (detail.querySelector(".head-check button.item-card-mark.is-checkbox:not(.is-question)") as HTMLButtonElement).click();
      await waitFor(() => expect(todoOf(s, "T9").state).toBe("done"), { timeout: 5000 });
      expect(todoOf(s, "T9").todo.answered_by).toBe("person");
      d.unmount();
    }
    const vT9 = await openApp("#/todos", { source: srcT9 });
    const rowT9 = await waitFor(() => vT9.getAllByTestId("todo-row").find((e) => e.dataset.id === "T9")!);
    const mark = rowT9.querySelector("button.item-card-mark.is-checkbox") as HTMLButtonElement;
    expect(mark.classList.contains("is-question")).toBe(false);
    mark.click();
    await waitFor(() => expect(todoOf(srcT9, "T9").state).toBe("done"), { timeout: 5000 });
    expect(answerSpy).toHaveBeenCalledWith("T9", { text: "" });
    await waitFor(() => expect(vT9.queryAllByTestId("todo-row").some((e) => e.dataset.id === "T9")).toBe(false));
    fireEvent.click(vT9.getByTestId("todo-finished-toggle"));
    const doneRow = await waitFor(() => vT9.getAllByTestId("finished-row").find((e) => e.dataset.id === "T9")!);
    (doneRow.querySelector("button.item-card-mark") as HTMLButtonElement).click();
    await waitFor(() => expect(vT9.getAllByTestId("todo-row").some((e) => e.dataset.id === "T9")).toBe(true));
    expect(todoOf(srcT9, "T9").state).toBe("waiting");
    vT9.unmount();

    for (const id of ["T12", "T2"]) {
      const s = new SyntheticSource({ todoList: true });
      const vList = await openApp("#/todos", { source: s });
      const r = await waitFor(() => vList.getAllByTestId("todo-row").find((e) => e.dataset.id === id)!);
      expect(r.querySelector("button.item-card-mark")).toBeNull();
      expect(r.querySelector("span.item-card-mark.is-question")).not.toBeNull();
      vList.unmount();
      const vDet = await openApp(`#/items/${id}`, { source: new SyntheticSource({ scene: s.scene }) });
      const det = await waitFor(() => vDet.container.querySelector("article[data-testid=screen-item]") as HTMLElement);
      await waitFor(() => expect(within(det).getByTestId("state").textContent).toMatch(/^결정 필요/));
      expect(det.querySelector(".head-check button")).toBeNull();
      vDet.unmount();
    }
  }, 15_000);

  test("ended goal to-do becomes endable and 완료 holds agent-ended & person-ended rows", async () => {
    for (const wide of [true, false]) {
      const sEnd = new SyntheticSource({ todoList: true });
      (sEnd.scene.rows.find((e): e is GoalItem => e.id === "G5" && e.kind === "goal")!).state = "done";
      todoOf(sEnd, "T12").todo.endable = true;
      const v = await openApp("#/todos", { source: sEnd, wide });
      const r = await waitFor(() => v.getAllByTestId("todo-row").find((e) => e.dataset.id === "T12")!);
      expect(r.querySelector("button.item-card-mark.is-checkbox")).not.toBeNull();
      expect(r.textContent).not.toContain("결정 필요");
      v.unmount();
      const p = await openApp("#/items/T12", { source: new SyntheticSource({ scene: sEnd.scene }), wide });
      const det = await waitFor(() => p.container.querySelector("article[data-testid=screen-item]") as HTMLElement);
      await waitFor(() => expect(det.querySelector(".head-check button.item-card-mark.is-checkbox")).not.toBeNull());
      expect(det.textContent).not.toContain("결정 필요");
      p.unmount();
    }
    const sEndCard = new SyntheticSource({ todoList: true });
    (sEndCard.scene.rows.find((e): e is GoalItem => e.id === "G5" && e.kind === "goal")!).state = "done";
    todoOf(sEndCard, "T12").todo.endable = true;
    const card12 = cardOf(todoOf(sEndCard, "T12"), { rows: sEndCard.scene.rows, names: new Map(), today: "2026-12-05", ticked: false });
    expect(card12.mark).toEqual({ kind: "checkbox", ticked: false });
    expect([card12.title, card12.status].join(" ")).not.toContain("결정 필요");

    const sFin = new SyntheticSource({ todoList: true });
    const endRow = (id: string, by: TodoItem["todo"]["answered_by"], src: TodoItem["todo"]["answer_source"]) => { const r = todoOf(sFin, id); r.state = "done"; r.on_person = false; r.todo.answered_by = by; r.todo.answer_source = src; };
    endRow("T9", "person", null); endRow("T12", "agent", "this_turn"); endRow("G3-ask", "agent", "earlier");
    const vFin = await openApp("#/todos", { source: sFin });
    const toggle = await waitFor(() => vFin.getByTestId("todo-finished-toggle"));
    expect(toggle.textContent).toBe("완료 3");
    fireEvent.click(toggle);
    expect(vFin.getAllByTestId("finished-row").map((e) => e.dataset.id)).toEqual(expect.arrayContaining(["T9", "T12", "G3-ask"]));
  }, 15_000);

  test("reopen only for person-ended to-dos, shows due label in 완료 and handles refusal", async () => {
    const mkEnded = (by: TodoItem["todo"]["answered_by"]): TodoItem => ({
      id: "t", kind: "todo", title: "우표 사기", state: "done", detail: [], since: 0, line: "", agent: "ag", doer: null, on_person: false,
      goal_id: null, task_id: null, conversation_id: null, due: null,
      todo: { answer: "", answered_by: by, answer_source: by === "agent" ? "this_turn" : null, note: null, opened_by: "person", judgement: false, went_ahead: false, endable: true, assignedAgent: null, prepared: null, material: "", options: [], reason: "", recommend: "" },
    });
    expect([reopenable(mkEnded("person")), reopenable(mkEnded("agent")), reopenable(mkEnded("core"))]).toEqual([true, false, false]);
    expect(story(mkEnded("person"), []).history.map((l) => l.text)).toEqual(["우표 사기", W.done]);

    const actions = new Actions(new Store(new SyntheticSource()), () => {});
    actions.answer("decide:T2", { kind: "item", id: "T2" }, { option: "금요일 오후" });
    actions.endToast();
    await waitFor(() => expect(todoOf(actions["store"]["source"] as SyntheticSource, "T2")?.state ?? "done").toBe("done"));
    const srcAct = new SyntheticSource();
    const act2 = new Actions(new Store(srcAct), () => {});
    act2.answer("decide:T2", { kind: "item", id: "T2" }, { option: "금요일 오후" });
    act2.endToast();
    await waitFor(() => expect(srcAct.scene.rows.find((r) => r.id === "T2")?.state).toBe("done"));
    expect(act2.pending().hidden.has("decide:T2")).toBe(true);
    await act2.reopen("T2");
    expect(srcAct.scene.rows.find((r) => r.id === "T2")?.state).toBe("waiting");
    expect(act2.pending().hidden.has("decide:T2")).toBe(false);

    const src = new SyntheticSource({ todoList: true });
    const due = src.scene.rows.find((r) => r.id === "T3")!.due!;
    const vOpen = await openApp("#/todos", { source: src });
    const before = await waitFor(() => vOpen.getAllByTestId("todo-row").find((e) => e.dataset.id === "T3")!);
    expect(before.textContent).toContain(dayLabel(due));
    expect(before.textContent).not.toContain(W.due);
    vOpen.unmount();

    const sDone = new SyntheticSource({ scene: src.scene });
    await sDone.answer("T3", { text: "" });
    const vDone = await openApp("#/todos", { source: sDone });
    (await waitFor(() => vDone.getByTestId("todo-finished-toggle"))).click();
    const rDone = await waitFor(() => within(vDone.getByTestId("todo-finished")).getAllByTestId("finished-row").find((e) => e.dataset.id === "T3")!);
    const lines = [...within(rDone).getByTestId("finished-when").children].map((l) => l.textContent);
    expect(lines[0]).toMatch(new RegExp(`^${W.done} \\d+월 \\d+일$`));
    expect(lines[1]).toBe(`${W.due} ${dayLabel(due)}`);

    vi.spyOn(sDone, "reopen").mockResolvedValueOnce({ ok: false, status: 409, detail: "the to-do is open, or an answer or the core ended it" });
    (rDone.querySelector(".item-card-mark") as HTMLButtonElement).click();
    await waitFor(() => expect(within(rDone).getByTestId("write-error").textContent).toBe(W.errNotReopenable));
    expect(vDone.getAllByTestId("finished-row").some((e) => e.dataset.id === "T3")).toBe(true);

    (rDone.querySelector(".item-card-mark") as HTMLButtonElement).click();
    await waitFor(() => expect(vDone.getAllByTestId("todo-row").some((e) => e.dataset.id === "T3")).toBe(true));
    expect(vDone.queryAllByTestId("finished-row").some((e) => e.dataset.id === "T3")).toBe(false);
  });

  test("approval cards translate codes without exposing secret fields and submit approve option", async () => {
    const COMMAND = "find . -maxdepth 1 -name no-such-file -delete; echo approved-run";
    const DEL = approvalOf("secret-delete");
    const cases: [string, Approval, string, string, RegExp][] = [
      ["secret_delete", DEL, "비밀 정보 삭제", "mail", / · test-vault$/],
      ["secret_share", approvalOf("secret-share"), "비밀 정보 공유", "mail", / · test-vault · mira\.ops · 7일 유효 · 한 번만 열림$/],
      ["find -delete", approvalOf("find-delete"), "찾은 파일 삭제", COMMAND, /^[^·]+$/],
      ["recursive delete", approvalOf("ssh-delete"), "폴더째 삭제", "ssh build-host 'rm -rf ~/work/tmp/x'", /^[^·]+$/],
      ["recursive+service", approvalOf("ssh-delete-restart"), "폴더째 삭제", "ssh build-host 'rm -rf ~/work/tmp/x && systemctl restart web'", /^[^·]+$/],
    ];
    for (const [title, approval, label, line, status] of cases) {
      const row: TodoItem = { id: `ap-${title}`, kind: "todo", title, state: "not_started", detail: [], since: 0, line: "", agent: "ag-1", doer: null, on_person: true, goal_id: null, task_id: null, conversation_id: null, due: null, todo: { answer: null, answered_by: null, answer_source: null, note: null, opened_by: "agent", judgement: true, went_ahead: false, endable: false, assignedAgent: null, prepared: null, material: "", options: ["approve", "reject"], reason: "", recommend: "", approval } };
      const src = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
      src.scene.rows.push(row);
      vi.spyOn(src, "agentTalkHistory").mockResolvedValue({ kind: "data", data: { agent: "ag-1", session_id: "s", messages: [{ id: "m1", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: row.id } }] }, at: 1 });
      const answer = vi.spyOn(src, "answer");
      const v = await openApp("#/talk/ag-1", { source: src });
      const card = await waitFor(() => within(v.getByTestId("agent-talk")).getByTestId("item-card"));
      expect(card.querySelector(".item-card-title")?.textContent).toBe(label);
      expect(card.querySelector(".item-card-command")?.textContent).toBe(line);
      // A title of its own (a secret's name, a mail's subject) reads as words; only a command is drawn as code.
      expect(card.querySelector(".item-card-command")?.classList.contains("is-code")).toBe(!approval.data?.title);
      expect(card.querySelector(".item-card-status")?.textContent).toMatch(status);
      expect([...card.querySelectorAll(".item-card-tile")].map((t) => t.textContent)).toEqual(["거절", "승인"]);
      expect(card.querySelector(".is-recommended")).toBeNull();
      for (const raw of ["secret_delete", "secret_share", "approve", "reject", "find -delete"]) expect(card.textContent?.replaceAll(COMMAND, "")).not.toContain(raw);
      (card.querySelectorAll(".item-card-tile")[1] as HTMLButtonElement).click();
      // Answered, it leaves the dock above the composer and is drawn folded where it was asked.
      const folded = await waitFor(() => { const each = within(v.getByTestId("agent-talk")).getByTestId("item-card"); expect(each.classList.contains("is-folded")).toBe(true); return each; });
      expect(folded.getAttribute("aria-label")).toBe(`${approval.words.text} · 승인`);
      await waitFor(() => expect(answer).toHaveBeenCalledWith(row.id, { option: "approve" }), { timeout: 10_000 });
      v.unmount();
    }

    const secRow: TodoItem = { id: "ap-val", kind: "todo", title: "secret_delete", state: "not_started", detail: [], since: 0, line: "", agent: "ag-1", doer: null, on_person: true, goal_id: null, task_id: null, conversation_id: null, due: null, todo: { answer: null, answered_by: null, answer_source: null, note: null, opened_by: "agent", judgement: true, went_ahead: false, endable: false, assignedAgent: null, prepared: null, material: "", options: ["approve", "reject"], reason: "", recommend: "", approval: { ...DEL, data: { ...DEL.data, value: "pw-7Hq2-never-drawn", password: "pw-7Hq2-never-drawn" } } } };
    const srcV = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
    srcV.scene.rows.push(secRow);
    vi.spyOn(srcV, "agentTalkHistory").mockResolvedValue({ kind: "data", data: { agent: "ag-1", session_id: "s", messages: [{ id: "m1", role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: secRow.id } }] }, at: 1 });
    const vVal = await openApp("#/talk/ag-1", { source: srcV });
    const cVal = await waitFor(() => within(vVal.getByTestId("agent-talk")).getByTestId("item-card"));
    expect(cVal.querySelector(".item-card-command")?.textContent).toBe("mail");
    expect(cVal.textContent).not.toContain("pw-7Hq2-never-drawn");
  }, 20_000);

  test("agents sort by newest message, held goals show 결정 대기 linking to todos, and decisions render origin/secret labels", async () => {
    const NOW = Math.floor(Date.now() / 1000);
    class Core extends SyntheticSource {
      async message(store: Store, agent: string) { this.talked(agent); await store.invalidate(routesFor([{ source: "talk", kind: "message", id: agent, at: NOW }], store)); }
    }
    const fourAgents = () => {
      const s = new Core({ now: NOW, delegatedTodos: true });
      s.scene.agents.agents[1]!.last_message_at = NOW - 300;
      s.scene.agents.agents[2]!.last_message_at = NOW - 60;
      s.scene.agents.agents[3]!.last_message_at = NOW - 3600;
      return s;
    };
    const listed = (root: Element) => [...root.querySelectorAll("[data-testid^=nav-talk-] a")].map((l) => l.getAttribute("href")!.split("/").pop()!);

    const vOrd1 = await openApp("#/talks", { source: fourAgents() });
    await waitFor(() => expect(listed(vOrd1.container)).toEqual(["ag-3", "ag-2", "ag-4", "ag-1"]));
    await waitFor(() => expect(window.location.hash).toBe("#/talk/ag-1"));
    expect(vOrd1.getByTestId("nav-talk-0").querySelector("a")?.getAttribute("aria-current")).toBe("page");
    vOrd1.unmount();

    const sOrd2 = fourAgents();
    const vOrd2 = await openApp("#/talk/ag-2", { source: sOrd2 });
    const thread = vOrd2.container.querySelector(".talk-pane")!.firstElementChild;
    await sOrd2.message(vOrd2.store, "ag-4");
    await waitFor(() => expect(listed(vOrd2.container)).toEqual(["ag-4", "ag-3", "ag-2", "ag-1"]));
    expect(vOrd2.container.querySelector("[aria-current=page]")?.getAttribute("href")).toMatch(/ag-2$/);
    expect(vOrd2.container.querySelector(".talk-pane")!.firstElementChild).toBe(thread);
    vOrd2.unmount();

    const sOrd3 = fourAgents();
    const vOrd3 = await openApp("#/talk", { wide: false, source: sOrd3 });
    await waitFor(() => expect(listed(vOrd3.container)).toEqual(["ag-3", "ag-2", "ag-4", "ag-1"]));
    expect(vOrd3.queryByTestId("agent-talk")).toBeNull();
    await sOrd3.message(vOrd3.store, "ag-1");
    await waitFor(() => expect(listed(vOrd3.container)).toEqual(["ag-1", "ag-3", "ag-2", "ag-4"]));
    vOrd3.unmount();

    const goalRow = (v: ReturnType<typeof render>, id: string) => within(v.getByTestId("screen-todos")).getAllByTestId("goal-row").find((r) => r.getAttribute("data-id") === id)!;
    const headState = (v: ReturnType<typeof render>) => waitFor(() => { const s = v.container.querySelector("article.detail [data-testid=state]") as HTMLElement | null; if (!s) throw new Error("wait"); return s; });
    const vHeld = await openApp("#/todos");
    expect(goalRow(vHeld, "G12").querySelector(".goal-status")?.textContent).toBe(READING_WORD.ceiling);
    fireEvent.click(goalRow(vHeld, "G12").querySelector("button")!);
    const sHeld = await headState(vHeld);
    expect(sHeld.textContent).toBe(READING_WORD.ceiling);
    fireEvent.click(within(sHeld).getByRole("link", { name: READING_WORD.ceiling }));
    await waitFor(() => expect(vHeld.queryByTestId("todo-panel")).toBeNull());
    vHeld.unmount();

    const vPlan = await openApp("#/todos", { source: new SyntheticSource({ todoList: true, now: NOW }) });
    expect(goalRow(vPlan, "G6").querySelector(".goal-status")?.textContent).not.toBe(READING_WORD.ceiling);
    fireEvent.click(goalRow(vPlan, "G6").querySelector("button")!);
    const sPlan = await headState(vPlan);
    expect(sPlan.textContent).toBe(STATE_WORD.in_progress);
    expect(within(sPlan).queryByRole("link")).toBeNull();
    vPlan.unmount();

    const vTask = await openApp("#/items/k-106");
    expect((await headState(vTask)).textContent).toBe(STATE_WORD.planned);
    vTask.unmount();

    const vG12 = await openApp("#/goals/G12");
    await headState(vG12);
    const det12 = vG12.container.querySelector("article.detail")!;
    expect(det12.textContent).not.toContain("ceiling");
    expect([...det12.querySelectorAll("[data-testid=state]")].map((s) => s.textContent)).toEqual([READING_WORD.ceiling]);
    vG12.unmount();

    const vOrig = await openApp("#/items/G1");
    const boxOrig = await waitFor(() => vOrig.getByTestId("item-decided"));
    const rowsOrig = within(boxOrig).getAllByTestId("decision-row");
    expect(rowsOrig.map((r) => [r.dataset.origin, r.querySelector(".decision-text")?.textContent])).toEqual([
      ["person", "노트는 기능별로 묶는다"],
      ["agent", "내부 변경은 노트에서 뺀다"],
      ["default", `${W.byDefault}${SEP}노트는 문서 폴더에 올린다`],
    ]);
    expect(rowsOrig.map((r) => r.querySelector(".mark") !== null)).toEqual([false, true, false]);
    const owner = vOrig.source.scene.agents.agents.find((a) => a.id === vOrig.source.scene.rows.find((r) => r.id === "G1")!.agent)!;
    expect(rowsOrig[1].querySelector(".mark")?.textContent).toBe(Array.from(owner.name)[0]);
    vOrig.unmount();

    const secSrc = new SyntheticSource({ now: NOW });
    const g1 = secSrc.scene.rows.find((r): r is GoalItem => r.id === "G1" && r.kind === "goal")!;
    g1.goal.decisions = [
      { sentence: "스테이징 키를 새로 만든다", data: null, origin: "person", tier: 1 },
      { sentence: null, data: { action: "add", title: "Staging DB", fields: ["username", "password"], vault: "Team Ops" }, origin: "agent", tier: 2 },
      { sentence: null, data: { action: "change", title: "Staging DB", fields: ["password"], vault: "Team Ops" }, origin: "agent", tier: 2 },
      { sentence: null, data: { action: "archive", title: "Old DB", vault: "Team Ops", restorable: true }, origin: "agent", tier: 2 },
    ];
    const vSec = await openApp("#/items/G1", { source: secSrc });
    const boxSec = await waitFor(() => vSec.getByTestId("item-decided"));
    expect(within(boxSec).getAllByTestId("decision-row").map((r) => r.querySelector(".decision-text")?.textContent)).toEqual([
      "스테이징 키를 새로 만든다",
      "비밀 정보 추가 · Staging DB · username, password · Team Ops",
      "비밀 정보 변경 · Staging DB · password · Team Ops",
      "비밀 정보 보관 · Old DB · Team Ops · 복원 가능",
    ]);
  });
});
