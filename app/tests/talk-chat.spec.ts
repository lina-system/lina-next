import { writeFileSync } from "node:fs";
import { approvalOf } from "../src/fixtures/approvals";
import { expect, test, type Locator, type Page, type WebSocketRoute } from "@playwright/test";
import { agentTalkPath, routePath, talkText, type AgentTalkHistory, type Item, type Items, type TalkRequest, type TodoItem } from "../src/api/client";
import { AGENT_REPLY_DELTAS, TALK_FRAME_MS } from "../src/data/synthetic-source";
import { APP, LIST_ROUTES, expectCounts, expectTexts, expectVisible, gotoSynthetic, phoneViewport, sendChat, serveCore } from "./helpers";

const NOON = Date.UTC(2026, 10, 10, 12);
const LONG_REPLY = [
  "## 오늘 정리\n\n**배포**는 금요일 오후, 순서는 아래와 같아요. `agents` 목록은 그대로 둬요.\n",
  "1. 변경 목록 모으기\n2. 검토 받기\n- [문서](https://example.com/docs)는 새 탭에서 열려요\n- [x](javascript:alert(1)) 는 링크가 아니에요\n- [ ] 배포 공지 쓰기\n- [x] 변경 목록 확인\n",
  '<img src=x onerror="window.__xss = 1"> 는 글자로만 보여요.\n\n```sh\nnpm run build && node .agents/skills/verify-lina-app/scripts/verify.mjs drive --all --with-a-very-long-flag-name-that-does-not-fit\n```\n',
  "| 단계 | 담당 | 예상 시간 | 상태 | 메모 |\n| --- | --- | ---: | --- | --- |\n| 변경 목록 | 에이전트 | 10분 | 진행 중 | 지난주 목록과 맞춰 봄 |\n| 검토 | 사람 | 30분 | 대기 | 금요일 오전까지 |\n",
  "> 배포 뒤에는 상태 탭을 확인해 주세요.",
].join("\n");

interface Core { socket: () => WebSocketRoute | null; answer: () => void; refuse: boolean; history: { id?: string; role: string; content: string; timestamp: number }[]; send: ((message: string, ts: number) => [string, unknown][]) | null; stall: boolean; }

async function openTalkCore(page: Page, ids = false, at = Date.now()): Promise<Core> {
  const now = Math.floor(at / 1000);
  const history = [
    { role: "user", content: "[LINA app]\n\n어디까지 왔어요?", timestamp: now - 86_400 },
    { role: "assistant", content: "변경 목록을 모으는 중이에요.", timestamp: now - 86_400 + 40 },
    { role: "assistant", content: "배포 순서는 답을 기다려요.", timestamp: now - 86_400 + 60 },
    { role: "user", content: "[LINA app]\n\n오늘 할 일을 정리해 주세요", timestamp: now - 120 },
    { role: "assistant", content: LONG_REPLY, timestamp: now - 100 },
  ].map((m, i) => (ids ? { id: `m_h${i}`, ...m } : m));
  let release = () => undefined as void;
  let held = new Promise<void>((r) => (release = r));
  let socket: WebSocketRoute | null = null;
  const core: Core = { socket: () => socket, answer: () => { release(); held = new Promise<void>((r) => (release = r)); }, refuse: false, history, send: null, stall: false };
  await serveCore(page, {
    onSocket: (s) => (socket = s),
    onApi: async (route, url) => {
      if (url.pathname === agentTalkPath("ag-1") && route.request().method() === "POST") {
        if (core.refuse) { await route.fulfill({ status: 429, json: { detail: "busy" } }); return true; }
        const ts = Math.floor(Date.now() / 1000);
        const frames = core.send ? core.send(talkText(route.request().postDataJSON() as TalkRequest), ts) : (await held, [["talk.started", { agent: "ag-1", session_id: "app-ag-1" }], ["assistant.delta", { session_id: "app-ag-1", run_id: "run-1", seq: 1, ts, message_id: "m1", delta: "네, **확인**했어요." }], ["assistant.completed", { session_id: "app-ag-1", run_id: "run-1", seq: 2, ts, message_id: "m1", content: "네, **확인**했어요." }], ["done", { session_id: "app-ag-1", run_id: "run-1", seq: 3, ts }]]);
        await route.fulfill({ status: 200, headers: { "Content-Type": "text/event-stream" }, body: frames.map(([e, d]) => `event: ${e}\ndata: ${JSON.stringify(d)}\n\n`).join("") });
        return true;
      }
      if (url.pathname === agentTalkPath("ag-1") && !core.stall) await route.fulfill({ json: { agent: "ag-1", session_id: "app-ag-1", messages: history } });
      return url.pathname === agentTalkPath("ag-1");
    },
  });
  await page.goto("/app/#/talk/ag-1");
  await expectTexts([[page.getByTestId("freshness-line"), ""]]);
  await expectCounts([[page.getByTestId("talk-reply"), 3]]);
  return core;
}

async function scrollMoves(scroller: Locator): Promise<() => Promise<unknown>> {
  await scroller.evaluate((el) => {
    const moves: { at: number; top: number; by: string }[] = [];
    (window as unknown as { __scrollMoves: typeof moves }).__scrollMoves = moves;
    const note = (by: string) => moves.push({ at: Math.round(performance.now()), top: Math.round(el.scrollTop), by });
    el.addEventListener("scroll", () => note("scroll event"));
    const proto = Element.prototype as unknown as Record<string, (...args: unknown[]) => unknown>;
    for (const name of ["scrollTo", "scrollBy", "scrollIntoView"]) { const real = proto[name]; proto[name] = function (this: Element, ...args: unknown[]) { note(`${name}(${JSON.stringify(args)}) on ${this.className}\n${new Error().stack}`); return real.apply(this, args); }; }
    const top = Object.getOwnPropertyDescriptor(Element.prototype, "scrollTop")!;
    Object.defineProperty(Element.prototype, "scrollTop", { ...top, set(this: Element, value: number) { note(`scrollTop = ${value} on ${this.className}\n${new Error().stack}`); top.set!.call(this, value); } });
  });
  return () => scroller.evaluate(() => (window as unknown as { __scrollMoves: unknown }).__scrollMoves);
}

test.describe("core-backed chat window", () => {
  test.use({ serviceWorkers: "block" });

  test("a long reply draws its markdown across the column: the code block and the table scroll sideways inside it, never the page, and no HTML from it runs", async ({ page }, info) => {
    await page.clock.setFixedTime(NOON);
    await openTalkCore(page, false, NOON);
    const [talk, reply] = [page.getByTestId("agent-talk"), page.getByTestId("agent-talk").getByTestId("talk-reply").last()];
    await expectTexts([[reply.locator("p.md-heading strong"), "오늘 정리"], [reply.locator("strong").nth(1), "배포"], [reply.locator("ol > li"), ["변경 목록 모으기", "검토 받기"]], [reply.locator("blockquote"), "배포 뒤에는 상태 탭을 확인해 주세요."], [reply.locator("li.md-task"), ["배포 공지 쓰기", "변경 목록 확인"]], [talk.getByTestId("talk-day"), ["어제", "오늘"]]]);
    expect(await reply.locator("ul, ol").evaluateAll((lists) => lists.map((l) => getComputedStyle(l).listStyleType))).toEqual(["decimal", "disc"]);
    const link = reply.getByRole("link", { name: "문서" });
    for (const [attr, val] of [["href", "https://example.com/docs"], ["target", "_blank"], ["rel", "noopener noreferrer"]] as const) await expect(link).toHaveAttribute(attr, val);
    await expectCounts([[reply.locator("a"), 1], [talk.locator("img, script"), 0], [reply.getByRole("checkbox"), 2]]);
    expect(await page.evaluate(() => (window as { __xss?: number }).__xss)).toBeUndefined();
    await expect(reply).toContainText('<img src=x onerror="window.__xss = 1">');
    for (const [box, checked] of [[reply.getByRole("checkbox", { name: "완료 안 됨" }), false], [reply.getByRole("checkbox", { name: "완료", exact: true }), true]] as const) {
      await expect(box).toBeDisabled();
      await expect(box).toBeChecked({ checked });
    }
    await expect(reply).not.toContainText("[ ]");
    const boxes = await reply.evaluate((el) => {
      const bubble = el.querySelector(".talk-bubble")!.getBoundingClientRect();
      const sideways = (sel: string) => { const b = el.querySelector(sel) as HTMLElement; const r = b.getBoundingClientRect(); return { scrolls: b.scrollWidth > b.clientWidth, inside: r.left >= bubble.left - 1 && r.right <= bubble.right + 1, overflow: getComputedStyle(b).overflowX }; };
      return { code: sideways(".md-code"), table: sideways(".md-table"), share: bubble.width / el.closest(".talk")!.getBoundingClientRect().width, font: getComputedStyle(el.querySelector(".md-code")!).fontFamily };
    });
    expect(boxes.code).toEqual({ scrolls: true, inside: true, overflow: "auto" });
    expect(boxes.table).toMatchObject({ inside: true, overflow: "auto" });
    expect(boxes.share).toBeGreaterThan(0.99);
    expect(boxes.font).toMatch(/mono/i);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth + 1)).toBe(true);
    if (!phoneViewport(page)) await expect(page.getByTestId("nav-talk-0").getByTestId("talk-preview")).toHaveText("오늘 정리");
    expect(await talk.getByTestId("talk-group").evaluateAll((all) => all.map((g) => [g.classList.contains("is-mine") ? "me" : "agent", g.querySelectorAll(".talk-turn").length, g.querySelectorAll(".mark").length, g.querySelectorAll("[data-testid=talk-time]").length].join(":")))).toEqual(["me:1:0:1", "agent:2:1:1", "me:1:0:1", "agent:1:1:1"]);
    await page.screenshot({ path: info.outputPath(`talk-markdown-${info.project.name}.png`) });
    await reply.locator(".md-table").scrollIntoViewIfNeeded();
    await reply.screenshot({ path: info.outputPath(`talk-markdown-reply-${info.project.name}.png`) });
  });

  test("read up while a reply comes in: the window stays put and 맨 아래로 counts it, then returns to the bottom", async ({ page }, info) => {
    const [core, talk, phone] = [await openTalkCore(page), page.getByTestId("agent-talk"), phoneViewport(page)];
    const scroller = phone ? page.locator(".phone-main") : talk.locator(".agent-talk-turns");
    const gap = () => scroller.evaluate((el) => Math.round(el.scrollHeight - el.scrollTop - el.clientHeight));
    expect(await gap()).toBeLessThanOrEqual(48);
    await sendChat(talk, "배포 전에 한 번 더 알려 주세요");
    await expect(talk.getByTestId("talk-mine").last()).toHaveAttribute("data-state", "sending");
    expect(await gap()).toBeLessThanOrEqual(48);
    await scroller.evaluate((el) => el.scrollTo(0, 0));
    const moves = await scrollMoves(scroller);
    const jump = talk.getByTestId("talk-jump");
    await expect(jump).toHaveAttribute("aria-label", "맨 아래로");
    core.answer();
    await expectCounts([[talk.getByTestId("talk-reply"), 4]]);
    await expect(jump).toHaveAttribute("aria-label", "맨 아래로 1");
    await expect(jump).toHaveText("1");
    const top = await scroller.evaluate((el) => el.scrollTop);
    if (top !== 0) { const record = info.outputPath("scroll-moves.json"); writeFileSync(record, JSON.stringify(await moves(), null, 2)); await info.attach("scroll-moves", { path: record, contentType: "application/json" }); }
    expect(top, "the window moved while the person read up; scroll-moves.json in test-results/ says what moved it").toBe(0);
    expect(((await jump.boundingBox())!).width).toBeGreaterThanOrEqual(phone ? 44 : 40);
    expect(await jump.evaluate((btn) => { const r = btn.getBoundingClientRect(); const at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2); return at !== null && btn.contains(at); })).toBe(true);
    await page.screenshot({ path: info.outputPath(`talk-jump-${info.project.name}.png`) });
    await jump.click();
    await expectCounts([[jump, 0]]);
    expect(await gap()).toBeLessThanOrEqual(48);
  });

  test("a card that takes the typing bubble's place keeps the window at the bottom", async ({ page }, info) => {
    const [core, talk, phone] = [await openTalkCore(page), page.getByTestId("agent-talk"), phoneViewport(page)];
    const scroller = phone ? page.locator(".phone-main") : talk.locator(".agent-talk-turns");
    const frame = (seq: number, ts: number) => ({ session_id: "app-ag-1", run_id: "run-card", seq, ts });
    core.send = (_msg, ts) => [["talk.started", { agent: "ag-1", session_id: "app-ag-1", message_id: "m_card_ask" }], ["message.started", { ...frame(1, ts), message: { id: "a-1", role: "assistant" } }], ["assistant.completed", { ...frame(2, ts), message_id: "a-1", content: "목표로 남겼어요." }], ["message.started", { ...frame(3, ts), message: { id: "a-card", role: "assistant", ref: { kind: "item", id: "G1" } } }], ["assistant.completed", { ...frame(4, ts), message_id: "a-card", content: "" }], ["done", frame(5, ts)]];
    core.stall = true;
    await sendChat(talk, "목표로 남겨 주세요");
    const card = talk.locator(".talk-card").last();
    await expect(card).toContainText("릴리스 노트 정리");
    await expectCounts([[talk.locator(".talk-typing"), 0]]);
    const edges = await card.evaluate((el, onPhone) => ({ bottom: Math.round(el.getBoundingClientRect().bottom), end: Math.round(onPhone ? document.querySelector(".agent-talk-form")!.getBoundingClientRect().top : document.querySelector(".agent-talk-turns")!.getBoundingClientRect().bottom) }), phone);
    expect(edges.bottom).toBeLessThanOrEqual(edges.end + 1);
    expect(await scroller.evaluate((el) => Math.round(el.scrollHeight - el.scrollTop - el.clientHeight))).toBeLessThanOrEqual(48);
    await page.screenshot({ path: info.outputPath(`talk-card-end-${info.project.name}.png`) });
  });

  test("a reply that broke off before the gateway kept it stays above the next exchange once the history is read again (lina-app#210)", async ({ page }, info) => {
    const [core, talk] = [await openTalkCore(page, true), page.getByTestId("agent-talk")];
    const frame = (seq: number, ts: number) => ({ session_id: "app-ag-1", run_id: `run-${seq}`, seq, ts });
    core.send = (_msg, ts) => [["talk.started", { agent: "ag-1", session_id: "app-ag-1", message_id: "m_broken" }], ["assistant.delta", { ...frame(1, ts), message_id: "r1", delta: "배포는" }], ["error", { ...frame(2, ts), cause: "ended_early" }]];
    await sendChat(talk, "배포는 언제예요?");
    await expectTexts([[talk.getByTestId("write-error"), "답이 중간에 끊김"]]);
    core.send = (message, ts) => { core.history.push({ id: "m_answered", role: "user", content: `[LINA app]\n\n${message}`, timestamp: ts }, { id: "m_answer", role: "assistant", content: "금요일 오후예요.", timestamp: ts }); return [["talk.started", { agent: "ag-1", session_id: "app-ag-1", message_id: "m_answered" }], ["assistant.completed", { ...frame(1, ts), message_id: "r2", content: "금요일 오후예요." }], ["done", frame(2, ts)]]; };
    await sendChat(talk, "다시 알려 주세요");
    await expectTexts([[talk.getByTestId("talk-reply").last(), "금요일 오후예요."]]);
    const at = Math.floor(Date.now() / 1000);
    core.history.push({ id: "m_other", role: "user", content: "[LINA app]\n\n다른 기기 질문", timestamp: at }, { id: "m_other_answer", role: "assistant", content: "다른 기기 답", timestamp: at });
    core.socket()?.send(JSON.stringify({ cursor: "c2", events: [{ source: "talk", kind: "message", id: "ag-1", at }] }));
    await expectTexts([[talk.getByTestId("talk-reply").last(), "다른 기기 답"], [talk.getByTestId("talk-mine"), ["어디까지 왔어요?", "오늘 할 일을 정리해 주세요", "배포는 언제예요?", "다시 알려 주세요", "다른 기기 질문"]]]);
    await expectCounts([[talk.getByTestId("talk-reply").filter({ hasText: "금요일 오후예요." }), 1]]);
    await page.screenshot({ path: info.outputPath(`talk-order-${info.project.name}.png`) });
  });

  test("a refused send says why in one line and a lost connection shows in the head", async ({ page }, info) => {
    const [core, talk] = [await openTalkCore(page), page.getByTestId("agent-talk")];
    core.refuse = true;
    const field = talk.getByRole("textbox", { name: "메시지" });
    await field.fill("가짜 질문 하나");
    await talk.getByRole("button", { name: "보내기" }).click();
    await expectTexts([[talk.getByTestId("write-error"), "에이전트가 바쁨"]]);
    await expect(field).toHaveValue("가짜 질문 하나");
    await page.screenshot({ path: info.outputPath(`talk-refused-${info.project.name}.png`) });
    await page.unrouteAll({ behavior: "ignoreErrors" });
    await page.route("**/api/**", (route) => route.abort());
    core.socket()?.send(JSON.stringify({ cursor: "c2", events: [{ source: "goals", kind: "updated", id: "T1", at: Math.floor(Date.now() / 1000) }] }));
    await expect(page.getByTestId("freshness-line")).toHaveText("연결 끊김", { timeout: 15_000 });
    await expect(page.locator(".bottombar")).toBeVisible({ visible: phoneViewport(page) });
    await page.screenshot({ path: info.outputPath(`talk-offline-${info.project.name}.png`) });
  });
});

test.describe("turn controls, approvals and secret writes", () => {
  test("a message sent just before opening another agent stays in its window, and the reply joins it there", async ({ page }) => {
    const phone = phoneViewport(page);
    const openAgent = async (index: number) => {
      if (phone && (await page.getByTestId("chat-back").count())) await page.getByTestId("chat-back").click();
      await page.getByTestId(`nav-talk-${index}`).getByRole("link").click();
      await expectVisible(page.getByTestId("agent-talk"));
    };
    await page.clock.install();
    await page.goto(`${APP}#/talk`);
    await openAgent(0);
    const talk = page.getByTestId("agent-talk");
    await expectTexts([[talk.getByTestId("talk-mine"), ["어디까지 왔어요?"]]]);
    const name = (await page.getByTestId("agent-talk-name").textContent()) ?? "";
    await page.clock.pauseAt(new Date(Date.now() + 60_000));
    await sendChat(talk, "오늘 어디까지 했어요?");
    await expect(talk.getByTestId("talk-live")).toBeAttached();
    await page.clock.runFor(TALK_FRAME_MS);
    await openAgent(1);
    await expect(page.getByTestId("agent-talk-name")).not.toHaveText(name);
    await page.clock.runFor(200);
    await openAgent(0);
    await page.clock.runFor(100);
    await expectTexts([[page.getByTestId("agent-talk-name"), name], [talk.getByTestId("talk-mine"), ["어디까지 왔어요?", "오늘 어디까지 했어요?"]]]);
    await expect(talk.getByTestId("talk-live")).toBeAttached();
    await page.clock.runFor(TALK_FRAME_MS * 10);
    await expectTexts([[talk.getByTestId("talk-reply").last().locator(".talk-bubble"), AGENT_REPLY_DELTAS.join("")], [talk.getByTestId("talk-mine"), ["어디까지 왔어요?", "오늘 어디까지 했어요?"]]]);
    await expectCounts([[talk.getByTestId("talk-live"), 0]]);
  });

  for (const keyboard of [0, 300]) {
    test(`a refused send's line is drawn on top, not under the field (keyboard ${keyboard}px)`, async ({ page }) => {
      test.skip(keyboard > 0 && !phoneViewport(page), "the keyboard inset is a phone's");
      await gotoSynthetic(page, "#/talk/ag-1", "&talk=busy", null);
      const talk = page.getByTestId("agent-talk");
      await expectVisible(talk);
      if (keyboard) await page.evaluate((px) => document.documentElement.style.setProperty("--keyboard-inset", `${px}px`), keyboard);
      await talk.getByRole("textbox", { name: "메시지" }).fill("가짜 질문 하나");
      await talk.getByRole("button", { name: "보내기" }).click();
      await expectTexts([[talk.getByTestId("write-error"), "에이전트가 바쁨"]]);
      await expect(talk.getByRole("textbox", { name: "메시지" })).toHaveValue("가짜 질문 하나");
      const line = (await page.getByTestId("write-error").boundingBox())!;
      expect(line.y >= 0 && line.y + line.height <= page.viewportSize()!.height - keyboard).toBe(true);
      expect(await page.getByTestId("write-error").evaluate((el) => { const b = el.getBoundingClientRect(); const hit = (x: number, y: number) => { const at = document.elementFromPoint(x, y); return at !== null && (at === el || el.contains(at)); }; return [hit(b.left + b.width / 2, b.top + b.height / 2), hit(b.left + 2, b.top + 2), hit(b.left + 2, b.bottom - 2)]; })).toEqual([true, true, true]);
    });
  }

  test("중단됨 stands under the person's bubble, which keeps its right edge", async ({ page }) => {
    await gotoSynthetic(page, "#/talk/ag-1", "", null);
    const talk = page.getByTestId("agent-talk");
    await expectVisible(talk.getByTestId("talk-mine").first());
    await sendChat(talk, "멈춰 주세요");
    await talk.getByTestId("talk-live").waitFor({ timeout: 5_000 });
    await talk.getByRole("button", { name: "중단" }).click();
    const [stoppedRow, heldRow] = [talk.locator("[data-testid=talk-mine]:has([data-testid=talk-stopped-turn])"), talk.locator("[data-testid=talk-mine]:not(:has([data-testid=talk-stopped-turn]))").first()];
    await expectTexts([[stoppedRow.getByTestId("talk-stopped-turn"), "중단됨"]]);
    const [bubble, mark, held] = await Promise.all([stoppedRow.locator(".talk-bubble").boundingBox(), stoppedRow.getByTestId("talk-stopped-turn").boundingBox(), heldRow.locator(".talk-bubble").boundingBox()]);
    expect(mark!.y >= bubble!.y + bubble!.height - 1 && Math.abs(bubble!.x + bubble!.width - (held!.x + held!.width)) <= 1).toBe(true);
  });

  test.describe("mocked card items", () => {
    test.use({ serviceWorkers: "block" });

    test("the approvals' to-do cards read what is being approved, in words", async ({ page }, info) => {
      const COMMAND = "find . -maxdepth 1 -name no-such-file -delete; echo approved-run";
      const base = { kind: "todo" as const, state: "not_started" as const, detail: [] as string[], since: 0, line: "", agent: "ag-1", doer: null, on_person: true, goal_id: null, task_id: null, conversation_id: null, due: null };
      const asked = { answer: null, answered_by: null, answer_source: null, note: null, opened_by: "agent" as const, judgement: true, went_ahead: false, endable: false, assignedAgent: null, prepared: null, material: "", options: ["approve", "reject"], reason: "", recommend: "" };
      const make = (id: string, title: string, approval: NonNullable<TodoItem["todo"]["approval"]>): TodoItem => ({ ...base, id, title, todo: { ...asked, approval } });
      const TODOS = [
        make("ap-del", "secret_delete", approvalOf("secret-delete")),
        make("ap-share", "secret_share", approvalOf("secret-share")),
        make("ap-find", "find -delete", approvalOf("find-delete")),
      ];
      await serveCore(page, { mutate: (_s, bodies) => { (bodies.get(routePath("items")) as Items).items.push(...TODOS); }, talk: { agent: "ag-1", session_id: "s", messages: TODOS.map((todo, at) => ({ id: `m${at}`, role: "assistant", content: "", timestamp: 1, ref: { kind: "item", id: todo.id } })) } as AgentTalkHistory });
      await page.goto("/app/#/talk/ag-1");
      // The newest waiting approval (on a tie, the last id) docks above the composer, after the thread.
      const cards = page.getByTestId("agent-talk").getByTestId("item-card");
      await expectTexts([[cards.locator(".item-card-title"), ["비밀 정보 삭제", "찾은 파일 삭제", "비밀 정보 공유"]], [cards.locator(".item-card-command"), ["mail", COMMAND, "mail"]]]);
      await expect(page.getByTestId("talk-dock").getByTestId("item-card")).toHaveAttribute("data-item", "ap-share");
      await expect(cards.nth(0).locator(".item-card-status")).toContainText("test-vault");
      await expect(cards.nth(2).locator(".item-card-status")).toContainText("test-vault · mira.ops · 7일 유효 · 한 번만 열림");
      for (const [at, bad] of [[0, /secret_delete|approve|reject/], [1, /find -delete|reject/], [2, /secret_share|approve|reject/]] as const) {
        await expect(cards.nth(at).locator(".item-card-tile")).toHaveText(["거절", "승인"]);
        await expect(cards.nth(at)).not.toContainText(bad);
      }
      await cards.nth(2).scrollIntoViewIfNeeded();
      await page.screenshot({ path: info.outputPath("approval-todo.png"), animations: "disabled" });
    });

    test("a declined approval of the history is folded to one line, before and after a reload", async ({ page }) => {
      const now = Math.floor(Date.now() / 1000);
      await serveCore(page, { talk: { agent: "ag-1", session_id: "app-ag-1", messages: [{ id: "m_h0", role: "user", content: "[LINA app]\n\n어디까지 왔어요?", timestamp: now - 120 }, { id: "m_h1", role: "assistant", content: "변경 목록을 모으는 중이에요.", timestamp: now - 100 }, { id: "call_2", role: "approval", content: "git force push (rewrites remote history)", timestamp: now - 60, question: { options: ["approve", "reject"], recommend: null, state: "answered", answer: "reject", answered_by: "person", answered_at: now - 50 } }, { id: "m_h2", role: "assistant", content: "올리지 않았어요.", timestamp: now - 40 }] } });
      await page.goto("/app/#/talk/ag-1");
      const talk = page.getByTestId("agent-talk");
      const conversation = () => talk.locator("[data-testid=talk-mine], [data-testid=talk-reply], [data-testid=talk-answered]").allInnerTexts();
      const checkFolded = async () => { await expectTexts([[talk.getByTestId("talk-answered"), "승인 · 거절"]]); await expectVisible(talk.getByRole("group", { name: "승인 · 거절" })); await expectCounts([[talk.getByTestId("talk-reply"), 2]]); };
      await checkFolded();
      const before = await conversation();
      expect(before).toHaveLength(4);
      await page.reload();
      await checkFolded();
      await expect.poll(conversation).toEqual(before);
    });

    test("a goal's decision rows read its secret writes by the app's labels", async ({ page }, info) => {
      await serveCore(page, { routes: [...LIST_ROUTES, ["item", "G1"]], mutate: (_s, bodies) => { (bodies.get(routePath("item", "G1")) as Item & { goal: { decisions: unknown[] } }).goal.decisions = [{ sentence: null, data: { action: "add", title: "Staging DB", fields: ["username", "password"], vault: "Team Ops" }, origin: "agent", tier: 2 }, { sentence: null, data: { action: "archive", title: "Old DB", vault: "Team Ops", restorable: true }, origin: "agent", tier: 2 }]; } });
      await page.goto("/app/#/items/G1");
      await expect(page.getByTestId("item-decided").getByTestId("decision-row").locator(".decision-text")).toHaveText(["비밀 정보 추가 · Staging DB · username, password · Team Ops", "비밀 정보 보관 · Old DB · Team Ops · 복원 가능"]);
      await page.screenshot({ path: `captures/secret-write-${info.project.name}.png`, animations: "disabled" });
    });
  });
});
