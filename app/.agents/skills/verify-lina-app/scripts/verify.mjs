#!/usr/bin/env node
// Launch, check, drive and tear down a disposable LINA web app for verification.
//
//   verify.mjs launch [--no-build]
//   verify.mjs doctor
//   verify.mjs drive <feature-id>... | --all
//   verify.mjs map
//   verify.mjs cleanup
//
// Every command works on one run directory, verify-runs/<VERIFY_RUN_ID> (default
// "local"), under the repository root. Evidence lands in <run>/evidence/ and survives
// cleanup. See ../SKILL.md for the full recipe.

import { spawn, spawnSync } from "node:child_process";
import { createServer } from "node:net";
import { appendFileSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { failingPairs, readTextLayers } from "./contrast.mjs";
import { previewReady } from "./preview-log.mjs";
import { readBuildVersion } from "../../../../scripts/version.ts";

const skillDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const repo = path.resolve(skillDir, "..", "..", "..");
const featuresDir = path.join(skillDir, "features");
const runId = process.env.VERIFY_RUN_ID || "local";
if (!/^[\w.-]+$/.test(runId)) fail(`VERIFY_RUN_ID must be letters, digits, '.', '_' or '-', got ${runId}`);
const runDir = path.join(repo, "verify-runs", runId);
const statePath = path.join(runDir, "state.json");
const evidenceRoot = path.join(runDir, "evidence");
const viteBin = path.join(repo, "node_modules", "vite", "bin", "vite.js");

// The synthetic scene's first screen (src/fixtures/synthetic.ts): the first agent's chat, with 할 일 6 and
// the three agents in core order. Doctor compares that screen, so a page showing anything else is not this
// run's instance. The board sidebar's counts are gone (lina-app#302).
const APP_PATH = "/app/?source=synthetic";
// A 10 by 10 picture for the picker.
const PICTURE_PNG = "iVBORw0KGgoAAAANSUhEUgAAAAoAAAAKCAYAAACNMs+9AAAAGElEQVQYV2NkYPhfz0AEYBxVSF+FABJADveWkH6oAAAAAElFTkSuQmCC";
const FIXTURE = { todos: "6", agents: "Pesk, Mirel, Quenna" };
const WIDTHS = [1280, 390];
// A device that already keeps a token (the key tests/kept-token.json holds), for a page that loads /app/ without ?source=synthetic.
const keptTokenAt = (page) => ({ cookies: [], origins: [{ origin: new URL(page.url()).origin, localStorage: [{ name: "lina-app:token", value: "token-a" }] }] });
const H2S = [
  "Platforms",
  "Intended behavior",
  "Sub-features",
  "How to get to it (user POV)",
  "Driving it with verify.mjs",
  "Gotchas",
  "Not goals",
];

function fail(message) {
  console.error(`verify: ${message}`);
  process.exit(1);
}

function log(message) {
  console.log(message);
}

function packageVersion() {
  return JSON.parse(readFileSync(path.join(repo, "package.json"), "utf8")).version;
}

function gitHead() {
  const result = spawnSync("git", ["rev-parse", "HEAD"], { cwd: repo, encoding: "utf8" });
  return result.status === 0 ? result.stdout.trim() : "unknown";
}

function readState() {
  if (!existsSync(statePath)) fail(`no instance for run ${runId}; run launch first (${statePath} is missing)`);
  return JSON.parse(readFileSync(statePath, "utf8"));
}

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.unref();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

function portFree(port) {
  return new Promise((resolve) => {
    const server = createServer();
    server.once("error", () => resolve(false));
    server.listen(port, "127.0.0.1", () => server.close(() => resolve(true)));
  });
}

async function loadChromium() {
  const { chromium } = await import(path.join(repo, "node_modules", "@playwright", "test", "index.mjs"));
  return chromium;
}

function waitForLogLine(logPath, ready, pid, timeoutMs) {
  return new Promise((resolve, reject) => {
    const deadline = Date.now() + timeoutMs;
    const check = () => {
      const text = existsSync(logPath) ? readFileSync(logPath, "utf8") : "";
      if (ready(text)) return resolve();
      if (!alive(pid)) return reject(new Error(`preview exited before it was ready:\n${text}`));
      if (Date.now() > deadline) return reject(new Error(`preview not ready after ${timeoutMs} ms:\n${text}`));
      setTimeout(check, 200);
    };
    check();
  });
}

async function launch(args) {
  if (existsSync(statePath)) {
    const state = JSON.parse(readFileSync(statePath, "utf8"));
    if (alive(state.pid)) fail(`run ${runId} already has an instance at ${state.url} (pid ${state.pid}); run cleanup or pick another VERIFY_RUN_ID`);
  }
  mkdirSync(runDir, { recursive: true });
  const distDir = path.join(runDir, "dist");
  if (!args.includes("--no-build")) {
    log("build: generating the client and building into the run directory");
    for (const [cmd, cmdArgs] of [
      ["npm", ["run", "generate"]],
      [process.execPath, [viteBin, "build", "--outDir", distDir, "--emptyOutDir"]],
    ]) {
      const result = spawnSync(cmd, cmdArgs, { cwd: repo, stdio: "inherit" });
      if (result.status !== 0) fail(`build step failed: ${cmd} ${cmdArgs.join(" ")}`);
    }
  }
  if (!existsSync(path.join(distDir, "index.html"))) fail(`no build at ${distDir}; run launch without --no-build`);

  const port = await freePort();
  const url = `http://127.0.0.1:${port}`;
  const logPath = path.join(runDir, "preview.log");
  const out = openSync(logPath, "w");
  const child = spawn(
    process.execPath,
    [viteBin, "preview", "--outDir", distDir, "--host", "127.0.0.1", "--port", String(port), "--strictPort"],
    { cwd: repo, detached: true, stdio: ["ignore", out, out] },
  );
  child.unref();
  const state = { runId, pid: child.pid, port, url, version: readBuildVersion(), revision: gitHead(), startedAt: new Date().toISOString() };
  writeFileSync(statePath, `${JSON.stringify(state, null, 2)}\n`);

  try {
    await waitForLogLine(logPath, (text) => previewReady(text, port), child.pid, 30_000);
    const problems = await checkInstance(state);
    if (problems.length) throw new Error(problems.join("\n"));
  } catch (error) {
    stopInstance(state);
    rmSync(statePath, { force: true });
    fail(`launch failed: ${error.message}`);
  }
  log(`ready: ${url} (pid ${child.pid}, run ${runId}, version ${state.version})`);
}

async function checkInstance(state) {
  const problems = [];
  if (!alive(state.pid)) problems.push(`process ${state.pid} is not running`);
  let response;
  try {
    response = await fetch(state.url + "/app/");
  } catch (error) {
    problems.push(`GET ${state.url} failed: ${error.message}`);
    return problems;
  }
  if (response.status !== 200) problems.push(`GET ${state.url}/app/ returned ${response.status}`);
  const chromium = await loadChromium();
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
    // The app opens on the first agent's chat.
    await page.goto(state.url + APP_PATH);
    await page.getByTestId("agent-talk").waitFor({ timeout: 10_000 });
    // The build string is no screen text (lina-app#207): the sidebar carries it as data-version.
    const version = await page.getByTestId("sidebar").first().getAttribute("data-version");
    if (version !== state.version) problems.push(`page shows version ${version}, the build of this run has ${state.version}`);
    const todos = (await page.getByTestId("nav-todos").getByTestId("nav-count").textContent())?.trim();
    const labels = [];
    for (const index of [0, 1, 2]) {
      const label = await page.getByTestId(`nav-talk-${index}`).locator(".nav-label").innerText();
      labels.push(label.trim());
    }
    const shown = { todos, agents: labels.join(", ") };
    if (JSON.stringify(shown) !== JSON.stringify(FIXTURE)) {
      problems.push(`page reads ${JSON.stringify(shown)}, not the fixture's ${JSON.stringify(FIXTURE)}; this is not the disposable fixture instance`);
    }
  } finally {
    await browser.close();
  }
  return problems;
}

async function doctor() {
  const state = readState();
  const problems = await checkInstance(state);
  const head = gitHead();
  const notes = head === state.revision ? [] : [`built at ${state.revision}, checkout is now ${head}; relaunch to drive the current code`];
  log(JSON.stringify({ run: runId, url: state.url, pid: state.pid, version: state.version, revision: state.revision, healthy: problems.length === 0, problems, notes }, null, 2));
  if (problems.length) process.exit(1);
}

function stopInstance(state) {
  if (!alive(state.pid)) return;
  try {
    process.kill(-state.pid, "SIGTERM");
  } catch {
    process.kill(state.pid, "SIGTERM");
  }
}

async function cleanup() {
  const state = readState();
  stopInstance(state);
  const deadline = Date.now() + 10_000;
  while (alive(state.pid) && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 100));
  if (alive(state.pid)) fail(`process ${state.pid} did not stop; it is still ours to stop (kill -TERM -${state.pid})`);
  if (!(await portFree(state.port))) fail(`port ${state.port} is still in use after pid ${state.pid} stopped`);
  rmSync(path.join(runDir, "dist"), { recursive: true, force: true });
  rmSync(statePath, { force: true });
  log(`stopped pid ${state.pid}, port ${state.port} is free; evidence kept in ${evidenceRoot}`);
}

// Feature drivers. Each one drives the page the way a person does and records every
// action with the state it produced. A failed check is a defect against the feature
// file's Intended behavior.

class Defect extends Error {}

function check(condition, message) {
  if (!condition) throw new Defect(message);
}

async function text(locator) {
  await locator.waitFor({ state: "visible", timeout: 10_000 });
  return (await locator.innerText()).trim();
}

// The app lives under /app/ on the core's origin; the drive always draws the synthetic scene.
// Always a fresh load: going to the address the page already shows only moves the hash and keeps the scene.
// Ready means the data is drawn and the change stream is open: the head's line is then empty (lina-app#187); a page
// whose stream cannot open (&live=down) is ready at 연결 중, since nothing is late before the stream was ever open
// (lina-app#172).
async function openApp(page, hash, query = "", line = "") {
  if (page.url() !== "about:blank") await page.goto("about:blank");
  await page.goto(APP_PATH + query + hash);
  await freshnessReads(page, line);
}

// An empty line draws nothing, so it is waited for attached, not visible.
async function freshnessReads(page, line) {
  await page.getByTestId("freshness-line").filter({ hasText: new RegExp("^" + line + "$") }).waitFor({ state: "attached", timeout: 10_000 });
}

// On a phone a tap pushes the next screen with a slide; it is in the document once the root drops data-nav.
async function settled(page) {
  await page.waitForFunction(() => !document.documentElement.dataset.nav);
}

// The synthetic turn's last frame (`done`) follows the reply's last piece by one frame (400 ms) and only then is its lane
// free: a message sent in between is steered into the turn that is ending and gets no reply of its own.
async function turnOver(page) {
  await page.waitForTimeout(1_000);
}

async function title(page) {
  return text(page.locator("[data-testid=screen-title]").first());
}

const hashOf = (page) => new URL(page.url()).hash;

async function waitCheck(promise, message) {
  try {
    await promise;
  } catch {
    check(false, message);
  }
}

async function waitHash(page, hash, message, timeout = 3_000) {
  await waitCheck(page.waitForFunction((target) => location.hash === target, hash, { timeout }), message);
}

async function finishAnimations(locator) {
  await locator.evaluate((element) => Promise.all(element.getAnimations().map((animation) => animation.finished)));
}

async function dragBy(page, locator, dx, dy) {
  const box = await locator.boundingBox();
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x + dx, y + dy, { steps: 8 });
  await page.mouse.up();
}

// Text under 4.5:1 that only a palette change clears (lina-app#213): white on the accent fill (a selected row, the
// current sidebar row in light), the accent as a text button's colour in light, and the state red and orange as words.
// The contrast sweep lets these exact pairs through and fails on any other. In dark the current sidebar row and the
// sidebar's red counts reach 4.5:1 (lina-app#232), so their pairs are not open.
const OPEN_CONTRAST = new Set([
  "#ffffff on #007aff",
  "#007aff on #ffffff",
  "#007aff on #f2f2f7",
  "#ff3b30 on #ffffff",
  "#ff3b30 on #f2f2f7",
  "#ff3b30 on #efeff4",
  "#ff9500 on #ffffff",
  "#ff9500 on #f2f2f7",
]);

// Rows show a title and the card's own name, both never cut (they wrap and the row grows, lina-app#156), and one
// status line (a stopped row's, with its ask, wraps at a word beside its button). A line drawn to wrap (a goal's title
// and done condition, a decision's question, lina-app#167) may take as many lines as it needs (lina-app#172). A work
// row's title or second line, or a line drawn to wrap, that is clipped or ends in an ellipsis is reported too.
export async function rowLines(page) {
  return page.locator("[data-testid=row]:not(.is-open) .lines").evaluateAll((all) =>
    all.flatMap((lines) => {
      const children = [...lines.children].filter((child) => child.getBoundingClientRect().height > 0);
      const lineHeight = (child) => parseFloat(getComputedStyle(child).lineHeight) || parseFloat(getComputedStyle(child).fontSize) * 1.35;
      const stoppedState = (child) => child.classList.contains("sub") && !child.matches(".row-sub, .stop-ask") && Boolean(child.closest(".is-stopped"));
      const workLine = (child) => Boolean(child.closest(".card-row")) && (child.classList.contains("title") || child.classList.contains("row-sub"));
      const wraps = (child) => workLine(child) || child.classList.contains("wrap-line");
      const allowed = (child) => (wraps(child) || stoppedState(child) ? Infinity : child.classList.contains("title") ? 2.5 : 1.5);
      const cut = children.filter((child) => wraps(child) && (child.scrollHeight > child.clientHeight + 1 || (getComputedStyle(child).textOverflow === "ellipsis" && child.scrollWidth > child.clientWidth + 1)));
      if (cut.length) return [lines.textContent.trim().slice(0, 40) + " (cut)"];
      const tall = children.filter((child) => child.getBoundingClientRect().height > lineHeight(child) * allowed(child) + 1);
      const asks = children.filter((child) => child.getAttribute("data-testid") === "stop-ask").length;
      // A row whose own card's name differs from its title adds it as its second line (lina-app#148, #152); a goal's done
      // condition is that line of a goal row, under its state line (lina-app#231).
      const subs = children.filter((child) => child.getAttribute("data-testid") === "row-sub" || (child.matches(".sub.wrap-line") && Boolean(child.closest(".goal-row")))).length;
      // A stopped or waiting row says its now line under its state line (lina-app#269), one line like the rest.
      const nows = children.filter((child) => child.getAttribute("data-testid") === "row-now").length;
      return children.length > 2 + Math.min(asks, 1) + Math.min(subs, 1) + Math.min(nows, 1) || tall.length ? [lines.textContent.trim().slice(0, 40) + " (" + children.length + " lines)"] : [];
    }),
  );
}

// The core's client API answering with the synthetic scene and the first agent's long conversation (tests/long-talk.ts),
// for a page that loads /app/ without ?source=synthetic. The routes are read in Node through Vite, from the same modules
// the specs import, so the drive and tests/layout-qa15.spec.ts serve one shape (lina-app#206).
// `sourceOptions` picks the scene and `edit` changes the source before it is read; the finished rows and every item's detail
// are served too, so a page keeps its copy and opens details.
async function serveScene(page, sourceOptions = {}, edit = () => {}) {
  const { createServer } = await import("vite");
  const server = await createServer({ root: repo, configFile: false, logLevel: "error", appType: "custom", server: { middlewareMode: true, hmr: false, ws: false }, optimizeDeps: { noDiscovery: true } });
  const bodies = new Map();
  let talk;
  let api;
  let scene;
  try {
    api = await server.ssrLoadModule("/src/api/client.ts");
    const { SyntheticSource } = await server.ssrLoadModule("/src/data/synthetic-source.ts");
    const { longTalk, LONG_TALK_TURNS } = await server.ssrLoadModule("/tests/long-talk.ts");
    const source = new SyntheticSource(sourceOptions);
    edit(source);
    for (const [name, id] of [["items"], ["items", api.finalItems()], ["agents"], ["settingsModels"]]) {
      const result = await source.read(name, id);
      if (result.kind === "data") bodies.set(api.routePath(name, id), result.data);
    }
    for (const row of source.scene.rows) {
      const result = await source.read("item", row.id);
      if (result.kind === "data") bodies.set(api.routePath("item", row.id), result.data);
    }
    talk = { history: longTalk("ag-1", Math.floor(Date.now() / 1000)), turns: LONG_TALK_TURNS };
    scene = source.scene;
  } finally {
    await server.close();
  }
  await page.route("**/api/**", (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === api.EVENTS_TICKET_PATH) return route.fulfill({ json: { ticket: "one-use", expires_in: 30 } });
    if (url.pathname === api.agentTalkPath("ag-1")) return route.fulfill({ json: talk.history });
    if (url.pathname.startsWith("/api/lina/agents/") && url.pathname.endsWith("/talk")) return route.fulfill({ json: { agent: "", session_id: null, messages: [] } });
    const body = bodies.get(url.pathname + url.search) ?? bodies.get(url.pathname);
    return body === undefined ? route.fulfill({ status: 404, json: { detail: "not found" } }) : route.fulfill({ json: body });
  });
  // `tail(cursor)` sends the stream's next message with no events, as the hub does between changes: the page writes its
  // kept copy at that cursor.
  let stream = null;
  await page.routeWebSocket(
    (url) => url.pathname === api.EVENTS_PATH,
    (socket) => {
      stream = socket;
      socket.send(JSON.stringify({ cursor: "c1", events: [] }));
    },
  );
  return { turns: talk.turns, scene, tail: (cursor) => stream?.send(JSON.stringify({ cursor, events: [] })) };
}

// A context like the drive's, with touch, to send the touches a finger would.
async function touchContext(page, options = {}) {
  const { width, height } = page.viewportSize();
  const context = await page.context().browser().newContext({ baseURL: new URL(page.url()).origin, viewport: { width, height }, deviceScaleFactor: 1, hasTouch: true, ...options });
  return context;
}

async function swipe(page, from, to) {
  await page.evaluate(
    ({ from, to }) => {
      const touch = (point) => new Touch({ identifier: 1, target: document.elementFromPoint(point.x, point.y) || document.body, clientX: point.x, clientY: point.y });
      const send = (type, point, active) => document.elementFromPoint(from.x, from.y).dispatchEvent(new TouchEvent(type, { bubbles: true, cancelable: true, touches: active ? [touch(point)] : [], changedTouches: [touch(point)] }));
      send("touchstart", from, true);
      for (let step = 1; step <= 6; step += 1) send("touchmove", { x: from.x + ((to.x - from.x) * step) / 6, y: from.y + ((to.y - from.y) * step) / 6 }, true);
      send("touchend", to, false);
    },
    { from, to },
  );
}

/** lina-app#286: stop, steer, and 이 다음에, each on a fresh load. `liveReplies` is the reply count while the first turn still streams. */
async function turnControls(page, step, where) {
  const box = page.getByTestId(where.testid);
  const field = () => box.getByRole("textbox", { name: "메시지" });
  const send = () => box.getByRole("button", { name: "보내기", exact: true });
  const bubbles = async () => (await box.getByTestId("talk-mine").locator(".talk-bubble").allInnerTexts()).map((line) => line.trim());
  await step("a message sent while a reply streams is shown and steers the turn (lina-app#286)", async () => {
    await openApp(page, where.hash);
    await field().fill("먼저");
    await field().press("Enter");
    await box.getByTestId("talk-live").waitFor({ timeout: 5_000 });
    check(await send().isDisabled(), "보내기 is enabled while the reply streams on an empty field");
    const doing = box.locator(".agent-talk-form > button[data-testid=doing-line]");
    check((await doing.innerText()).trim() === "답하는 중", "the line above the field reads " + (await doing.innerText()));
    check(await box.getByTestId("talk-stop").isVisible(), "중단 does not show while the reply streams");
    check((await page.getByTestId("pinned-bar").count()) === 0, "a to-do strip shows during a turn");
    check((await box.getByTestId("after-this").count()) === 0, "이 다음에 shows on an empty field");
    await field().fill("이어서");
    check(!(await send().isDisabled()), "보내기 stays disabled once the field has text");
    check((await box.getByTestId("after-this").getAttribute("aria-pressed")) === "false", "이 다음에 starts pressed");
    await send().click();
    const lines = [...where.earlier, "먼저", "이어서"];
    await box.getByTestId("talk-mine").nth(lines.length - 1).waitFor({ timeout: 3_000 });
    const shown = await bubbles();
    check(JSON.stringify(shown) === JSON.stringify(lines), "the messages read " + JSON.stringify(shown));
    check((await box.getByTestId("write-error").count()) === 0, "a steer shows an error");
    check((await box.getByTestId("talk-live").count()) === 1, "the running reply stopped");
    check((await box.getByTestId("talk-reply").count()) === where.liveReplies, "the steered message opened its own reply");
    return shown.join(" / ");
  });
  await step("이 다음에 queues the message until the running turn ends (lina-app#286)", async () => {
    await openApp(page, where.hash);
    await field().fill("먼저");
    await field().press("Enter");
    await box.getByTestId("talk-live").waitFor({ timeout: 5_000 });
    await field().fill("나중");
    await box.getByTestId("after-this").click();
    check((await box.getByTestId("after-this").getAttribute("aria-pressed")) === "true", "이 다음에 did not press");
    await send().click();
    const lines = [...where.earlier, "먼저", "나중"];
    await box.getByTestId("talk-mine").nth(lines.length - 1).waitFor({ timeout: 3_000 });
    check(JSON.stringify(await bubbles()) === JSON.stringify(lines), "the messages read " + JSON.stringify(await bubbles()));
    check((await box.getByTestId("write-error").count()) === 0, "a queued message shows an error");
    check((await box.getByTestId("talk-reply").count()) === where.liveReplies, "the queued message answered before the running turn ended");
    await box.getByTestId("talk-reply").nth(where.liveReplies).waitFor({ timeout: 15_000 });
    return (await box.getByTestId("talk-reply").count()) + " replies";
  });
  await step("중단 ends the running turn, and the next message starts a new one (lina-app#286)", async () => {
    await openApp(page, where.hash);
    await field().fill("멈춰 주세요");
    await field().press("Enter");
    await box.getByTestId("talk-live").waitFor({ timeout: 5_000 });
    await box.getByRole("button", { name: "중단" }).click();
    const stopped = box.getByTestId("talk-stopped-turn");
    await waitCheck(stopped.waitFor({ timeout: 5_000 }), "the turn did not read 중단됨");
    check((await stopped.innerText()).trim() === "중단됨", "the stopped line reads " + (await stopped.innerText()));
    check((await box.getByTestId("write-error").count()) === 0, "a stopped turn reads 답을 받지 못함");
    check((await box.getByTestId("talk-live").count()) === 0, "the typing dots stayed");
    await field().fill("다시");
    await field().press("Enter");
    await waitCheck(box.getByTestId("talk-live").waitFor({ timeout: 5_000 }), "the next message did not start a turn");
    return "중단됨, then a new turn";
  });
}

const drivers = {
  async "item-detail"(page, step) {
    const history = async () => {
      const rows = page.getByTestId("item-history").getByTestId("history-row");
      await rows.first().waitFor();
      return (await rows.allInnerTexts()).map((line) => line.trim());
    };
    const clock = /^(?:어제 |\d+월 \d+일 )?\d\d:\d\d · /;
    await step("a running task: why, then three runs", async () => {
      await openApp(page, "#/items/k-101");
      await page.getByTestId("screen-item").waitFor();
      const why = (await page.getByTestId("item-why").innerText()).replace(/\s+/g, " ");
      check(why.includes("릴리스 노트에 바뀐 점을 빠짐없이 실으려고") && !why.includes("병합된 변경이 빠짐없이 목록에 있음"), "왜 reads " + why);
      const lines = await history();
      check(lines.length === 3 && !lines.includes("등록"), "기록 reads " + JSON.stringify(lines));
      check(lines.every((line) => clock.test(line) && !/글결|솔방울|징검돌|모래톱|물레방아/.test(line)), "a run is not its time, state word and line: " + JSON.stringify(lines));
      check(lines[0].includes("검증 통과") && !lines[0].includes("완료"), "the first run reads " + lines[0]);
      check(lines[1].includes("검증 실패") && lines[1].includes("변경마다 한 줄 요약이 빠짐"), "the second run reads " + lines[1]);
      check(lines[2].includes("진행 중"), "the last run reads " + lines[2]);
      return lines.join(" | ");
    });
    await step("the status line is the core's reading: a queued task reads 대기열, its waiting goal 대기열 (lina-app#411), a checking task 검증 중, a goal waiting on the person 결정 필요, never 진행 중 (lina-app#337)", async () => {
      const state = async (id) => {
        await openApp(page, "#/items/" + id);
        const shown = page.locator("[data-testid=screen-item], [data-testid=screen-goal]").getByTestId("state").first();
        await shown.waitFor();
        return (await shown.innerText()).trim();
      };
      const read = { "k-107": await state("k-107"), G10: await state("G10"), "k-108": await state("k-108"), G3: await state("G3") };
      check(read["k-107"] === "대기열", "the queued task reads " + read["k-107"]);
      check(read.G10 === "대기열", "its goal reads " + read.G10);
      check(read["k-108"] === "검증 중", "the checking task reads " + read["k-108"]);
      check(read.G3 === "결정 필요", "the goal waiting on the person reads " + read.G3);
      return JSON.stringify(read);
    });
    await step("a goal shows its own line and one way to its agent's chat, no talk box, the same after a reload (lina-app#337, #430)", async () => {
      await openApp(page, "#/items/G1");
      const goal = page.getByTestId("screen-goal");
      const read = async () => {
        await goal.getByTestId("goal-line").waitFor();
        await goal.getByTestId("item-chat").waitFor();
        const line = (await goal.getByTestId("goal-line").innerText()).trim();
        const talk = await goal.locator("[data-testid=talk], [data-testid=talk-mine], [data-testid=talk-reply], textarea").count();
        return { line, way: (await goal.getByTestId("item-chat").innerText()).trim(), talk };
      };
      const before = await read();
      check(before.line.length > 0, "the goal line is empty");
      check(before.way.endsWith("대화 ›"), "the way to the chat reads " + before.way);
      check(before.talk === 0, "the goal's detail draws " + before.talk + " talk nodes");
      await page.reload();
      const after = await read();
      check(JSON.stringify(after) === JSON.stringify(before), "after a reload it reads " + JSON.stringify(after));
      return before.line + " | " + before.way;
    });
    await step("an unverified run reads 검증 중, never 완료", async () => {
      await openApp(page, "#/items/k-104");
      await history();
      const run = (await page.getByTestId("item-history").locator("[data-kind=run]").first().innerText()).trim();
      check(Boolean(run && run.includes("검증 중") && !run.includes("완료")), "the item run reads " + run);
      return run ?? "";
    });
    await step("a stopped task: head 중단됨 · 52분 전, and its last run with no line reads 중단됨 alone (lina-app#411)", async () => {
      await openApp(page, "#/items/k-103");
      const head = (await page.locator(".detail-head .sub").first().innerText()).trim();
      check(head === "중단됨 · 52분 전", "the head reads " + head);
      const lines = await history();
      check(new RegExp(clock.source + "중단됨$").test(lines.at(-1)), "the last 기록 line reads " + lines.at(-1));
      return head + "; " + lines.at(-1);
    });
    await step("a closed task: the 할 일 it raised, a close, and nothing that reopens it", async () => {
      await openApp(page, "#/items/k-105");
      const box = page.getByTestId("item-check");
      await box.waitFor();
      const link = box.getByRole("link");
      const title = (await link.innerText()).trim();
      const prepared = (await box.locator(".sub").innerText()).trim();
      check(title === "복구 연습에 쓸 두 시간 확인 필요", "할 일 reads " + title);
      check(/^.+ · 이번 주 후보 시간 두 개를 골라 둠$/.test(prepared), "the line under it reads " + prepared);
      check((await link.getAttribute("href")) === "#/items/G3-ask", "the link opens " + (await link.getAttribute("href")));
      await link.click();
      await waitHash(page, "#/items/G3-ask", "the link opened " + page.url());
      await openApp(page, "#/items/k-105");
      const lines = await history();
      check(clock.test(lines.at(-1)) && lines.at(-1).includes(" · 완료 · 지난 한 달 백업이 모두 끝까지 돌았음"), "기록 ends " + lines.at(-1));
      const reopen = await page.getByTestId("screen-item").getByRole("button").evaluateAll((buttons) => buttons.map((button) => (button.getAttribute("aria-label") || button.textContent || "").trim()).filter((name) => /다시 열|되돌리|재개/.test(name)));
      check(reopen.length === 0, "a closed item can be reopened: " + reopen.join(" | "));
      return title + "; " + lines.at(-1);
    });
    await step("a follow-up links the task it follows, and draws no 기록", async () => {
      await openApp(page, "#/items/k-106");
      const box = page.getByTestId("item-follows");
      await box.waitFor();
      const link = box.getByRole("link");
      const title = (await link.innerText()).trim();
      check(title === "백업: 지난 기록 살펴보기", "이어서 reads " + title);
      check((await link.getAttribute("href")) === "#/items/k-105", "the link opens " + (await link.getAttribute("href")));
      check((await page.getByTestId("item-history").count()) === 0, "기록 is drawn");
      await link.click();
      await waitHash(page, "#/items/k-105", "the link opened " + page.url());
      return title + " → " + hashOf(page);
    });
    const article = page.getByTestId("screen-item");
    // lina-app#386: who keeps the to-do, and no place to type or answer on its detail.
    const keptOnly = async (id) => {
      await article.getByTestId("item-keeper").waitFor();
      const keeper = (await article.getByTestId("item-keeper").innerText()).trim();
      check(/^\S+ 챙김$/.test(keeper), id + " keeper reads " + keeper);
      check((await article.getByRole("textbox").count()) === 0, id + " has a text field");
      for (const testid of ["talk", "item-talk-history", "decision", "decision-answer"]) check((await article.getByTestId(testid).count()) === 0, id + " draws " + testid);
      return keeper;
    };
    await step("an agent's to-do with choices, an agent's question with none and the person's own to-do: the keeper and the way to its chat, no text box, no answer (lina-app#386)", async () => {
      const read = [];
      for (const id of ["T2", "T12", "T3"]) {
        await openApp(page, "#/items/" + id);
        const keeper = await keptOnly(id);
        const way = (await article.getByTestId("item-chat").innerText()).trim();
        check(/^\S+[와과] 대화 ›$/.test(way), id + " way to the chat reads " + way);
        read.push(id + ": " + keeper + ", " + way);
      }
      check((await article.getByTestId("item-due").count()) === 1 && !(await article.innerText()).includes("결정 필요"), "the person's own to-do reads " + (await article.innerText()));
      await openApp(page, "#/items/T2");
      await keptOnly("T2");
      check((await article.getByRole("button", { name: /금요일 오후|월요일 오전/ }).count()) === 0, "T2 offers its choices on the detail");
      const why = (await page.getByTestId("item-why").innerText()).replace(/\s+/g, " ");
      check(why.includes("금요일 오후가 사용량이 가장 적어요."), "왜 reads " + why);
      return read.join(" | ");
    });
    await step("the way to the chat opens the keeper's chat at the card: its window, and in the 할 일 view its panel; the one text box is 메시지", async () => {
      const read = [];
      for (const [from, to] of [["#/items/T2", "#/talk/ag-1?card=T2"], ["#/todos?detail=T3", "#/todos?chat=ag-1&card=T3"]]) {
        await openApp(page, from);
        await page.getByTestId("item-chat").click();
        await waitHash(page, to, from + " opened " + hashOf(page));
        await page.getByRole("textbox", { name: "메시지" }).waitFor();
        // The 할 일 view's add form (할 일, 마감일) is no box for talking.
        if (to.startsWith("#/talk/")) check((await page.getByRole("textbox").count()) === 1, to + " has " + (await page.getByRole("textbox").count()) + " text boxes");
        read.push(from + " → " + to);
      }
      return read.join(" | ");
    });
    await step("from the chat: in the agent's sidebar the detail draws no way to the chat; the card's tile answers, and 기록 holds the question with the answer", async () => {
      const question = "가족 앨범을 누구까지 볼 수 있게 할까요?";
      await openApp(page, "#/talk/ag-1", "&cards=demo");
      const chat = page.getByTestId("agent-talk");
      await chat.getByRole("button", { name: question }).click();
      await keptOnly("c-ask-1");
      // The chat stays drawn beside or under the sidebar: its one text box is the only one, at both widths (lina-app#514).
      const ways = await article.getByTestId("item-chat").count();
      check(ways === 0, "ways to the chat: " + ways);
      check((await page.getByRole("textbox").count()) === 1, "text boxes on screen: " + (await page.getByRole("textbox").count()));
      await chat.getByRole("button", { name: "친구까지", exact: true }).click();
      await waitCheck(page.waitForFunction(() => window.__linaScene.rows.find((row) => row.id === "c-ask-1").todo.answer === "친구까지", null, { timeout: 5_000 }), "the tile did not answer the to-do");
      await chat.getByRole("button", { name: new RegExp("가족 앨범") }).first().click();
      const row = page.getByTestId("item-history").getByTestId("history-row").filter({ hasText: question + " · 친구까지" });
      await waitCheck(row.waitFor({ timeout: 15_000 }), "기록 has no question with the answer");
      return (await row.innerText()).trim();
    });
  },

  // lina-app#514: the agent's sidebar, a stack of what the chat opened, beside the chat or as a sheet over it, and the
  // chat list's order and dot. The first agent's chat holds goal cards and a report card (`&cards=demo&reports=demo`).
  async sidebar(page, step) {
    const wide = page.viewportSize().width >= 900;
    const QUERY = "&chats=demo&cards=demo&reports=demo";
    const side = () => page.getByTestId("side-panel");
    const panel = () => page.getByTestId("talk-panel");
    const card = () => page.locator('[data-testid=item-card][data-item="G7"]').getByRole("button", { name: "가족 사진첩 정리" });
    const hash = () => new URL(page.url()).hash;
    const openChat = async () => {
      await openApp(page, "#/talk/ag-1", QUERY);
      await page.getByTestId("agent-talk").waitFor();
    };
    // The top of the conversation's scroller: the message that reaches below its top edge and where it starts under it.
    const edge = () =>
      page.evaluate((phone) => {
        const scroller = document.querySelector(phone ? ".phone-main" : ".agent-talk-turns");
        const top = scroller.getBoundingClientRect().top;
        const items = [...document.querySelectorAll("ol.talk > li")];
        const index = items.findIndex((item) => item.getBoundingClientRect().bottom > top + 1);
        return { index, offset: Math.round(items[index].getBoundingClientRect().top - top), scroll: Math.round(scroller.scrollTop) };
      }, !wide);
    const waitFor = (fn, arg) => page.waitForFunction(fn, arg, { timeout: 5_000 });
    await step("the panel button opens the agent's page with one close and no back; a card's item has back and close; back returns; closing clears the stack", async () => {
      await openChat();
      await panel().click();
      await side().getByTestId("side-agent").waitFor();
      check((await side().getByTestId("side-back").count()) === 0 && (await side().getByTestId("side-close").count()) === 1, "the agent's page has a back control or not one close");
      check(hash() === "#/talk/ag-1/me", "the address is " + hash());
      await side().getByTestId("side-close").click();
      await side().waitFor({ state: "detached" });
      await card().click();
      await waitFor(() => location.hash === "#/talk/ag-1/items/G7");
      check((await text(side().getByTestId("side-title"))) === "목표", "the head reads " + (await text(side().getByTestId("side-title"))));
      check((await side().getByTestId("side-back").count()) === 1 && (await side().getByTestId("side-close").count()) === 1, "the item has no back and close");
      await side().getByTestId("side-back").click();
      await side().getByTestId("side-agent").waitFor();
      await card().click();
      await side().getByTestId("side-back").waitFor();
      await side().getByTestId("side-close").click();
      await side().waitFor({ state: "detached" });
      await panel().click();
      await side().getByTestId("side-agent").waitFor();
      check((await side().getByTestId("side-back").count()) === 0, "the panel button reopened on the item");
      return "me -> items/G7 -> back -> close -> panel: the agent's page";
    });
    await step("the status line opens the activity; a goal stacks on top and back returns to the activity", async () => {
      await openChat();
      await page.getByTestId("doing-line").click();
      await side().getByTestId("side-activity").waitFor();
      check((await text(side().getByTestId("side-title"))) === "활동", "the head reads " + (await text(side().getByTestId("side-title"))));
      const goals = await side().getByTestId("side-goal").count();
      check(goals >= 2, "the activity lists " + goals + " goals");
      await side().getByTestId("side-goal").first().getByRole("button").click();
      check((await text(side().getByTestId("side-title"))) === "목표" && (await side().getByTestId("side-back").count()) === 1, "the goal is not on top with a back control");
      await side().getByTestId("side-back").click();
      await side().getByTestId("side-activity").waitFor();
      return goals + " goals; " + hash();
    });
    await step("the browser's back returns to the plain conversation in one step, from the agent's page, an item and a goal in the activity", async () => {
      const opens = [
        ["the agent's page", () => panel().click()],
        ["a card's item", () => card().click()],
        [
          "a goal in the activity",
          async () => {
            await page.getByTestId("doing-line").click();
            await side().getByTestId("side-goal").first().getByRole("button").click();
            await side().getByTestId("side-back").waitFor();
          },
        ],
      ];
      const read = [];
      for (const [name, open] of opens) {
        await openChat();
        await open();
        await side().waitFor();
        await page.goBack();
        await side().waitFor({ state: "detached", timeout: 5_000 });
        check(hash() === "#/talk/ag-1", "from " + name + " back went to " + hash());
        read.push(name);
      }
      return read.join(", ");
    });
    await step(wide ? "another agent has its own state, and the first agent's open sidebar is still there on return" : "another agent opens plain, from the list", async () => {
      await openChat();
      await card().click();
      await side().getByTestId("side-back").waitFor();
      if (!wide) await page.getByTestId("chat-back").click();
      await page.getByTestId("nav-talk-2").getByRole("link").click();
      await page.getByTestId("agent-talk").waitFor();
      check((await side().count()) === 0, "another agent's chat opened with a sidebar");
      if (!wide) return "the third agent opens plain";
      await page.getByTestId("nav-talk-0").getByRole("link").click();
      await waitFor(() => location.hash === "#/talk/ag-1/items/G7");
      check((await side().getByTestId("side-back").count()) === 1, "the first agent's item is not open on return");
      return hash();
    });
    await step("the chat never moves: the top message and its offset hold while the sidebar opens, switches and closes", async () => {
      await openChat();
      await page.getByTestId("agent-talk").getByTestId("report-card").first().waitFor();
      const scroller = page.locator(wide ? ".agent-talk-turns" : ".phone-main");
      await scroller.evaluate((element) => (element.scrollTop = element.scrollHeight - element.clientHeight - 700));
      await page.waitForTimeout(300);
      const start = await edge();
      check(start.scroll > 0, "the chat is not scrolled up");
      const moves = [
        ["opened", () => panel().click()],
        ["switched to the activity", async () => {
          await side().getByTestId("side-close").click();
          await side().waitFor({ state: "detached" });
          await page.getByTestId("doing-line").click();
          await side().getByTestId("side-activity").waitFor();
        }],
        ["switched to a goal", () => side().getByTestId("side-goal").first().getByRole("button").click()],
        ["went back", () => side().getByTestId("side-back").click()],
      ];
      const seen = [];
      for (const [name, move] of moves) {
        await move();
        await page.waitForTimeout(400);
        const now = await edge();
        check(now.index === start.index && now.offset === start.offset, name + ": the top message is " + now.index + " at " + now.offset + ", it was " + start.index + " at " + start.offset);
        seen.push(name);
      }
      await side().getByTestId("side-close").click();
      await side().waitFor({ state: "detached" });
      await page.waitForTimeout(400);
      const closed = await edge();
      check(closed.index === start.index && closed.offset === start.offset && closed.scroll === start.scroll, "after the close the chat reads " + JSON.stringify(closed) + ", it was " + JSON.stringify(start));
      // At its end the last message stays above the status line, closed and with the sidebar open.
      await scroller.evaluate((element) => (element.scrollTop = element.scrollHeight));
      const clear = () =>
        page.evaluate(() => {
          const last = [...document.querySelectorAll("ol.talk > li")].at(-1).getBoundingClientRect();
          return Math.round(document.querySelector("[data-testid=doing-line]").getBoundingClientRect().top - last.bottom);
        });
      check((await clear()) >= 0, "closed, the last message is under the status line");
      await panel().click();
      await side().waitFor();
      await page.waitForTimeout(400);
      check((await clear()) >= 0, "open, the last message is under the status line");
      return seen.join(", ") + "; start " + JSON.stringify(start);
    });
    await step(wide ? "beside the chat at 1280, a sheet at 900 wide" : "a sheet at half height, dragged to full, back to half, then closed", async () => {
      await openChat();
      await panel().click();
      await side().waitFor();
      if (wide) {
        check((await side().getAttribute("data-form")) === "aside", "the form is " + (await side().getAttribute("data-form")));
        const size = page.viewportSize();
        await page.setViewportSize({ width: 900, height: size.height });
        await waitFor(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-form") === "sheet");
        await page.setViewportSize(size);
        await waitFor(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-form") === "aside");
        return "aside, sheet at 900, aside again";
      }
      check((await side().getAttribute("data-form")) === "sheet" && (await side().getAttribute("data-height")) === "half", "the sheet is not at half height");
      await finishAnimations(side());
      const height = page.viewportSize().height;
      const box = await side().boundingBox();
      check(box.height / height > 0.4 && box.height / height < 0.7, "the sheet is " + Math.round((100 * box.height) / height) + " % tall");
      const head = await page.getByTestId("agent-talk-name").boundingBox();
      check(head.y + head.height < box.y, "the chat's head is under the sheet");
      const grab = page.getByTestId("side-grab");
      await dragBy(page, grab, 0, -300);
      await waitFor(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-height") === "full");
      await dragBy(page, grab, 0, 200);
      await waitFor(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-height") === "half");
      await dragBy(page, grab, 0, 300);
      await side().waitFor({ state: "detached", timeout: 5_000 });
      return "half, full, half, closed";
    });
    await step("the list: the agents by newest message, a dot on a chat not shown, gone after opening it and after a reload", async () => {
      const dotted = () => page.locator("[data-testid^=nav-talk-]").evaluateAll((rows) => rows.filter((row) => row.querySelector("[data-testid=talk-unseen]")).map((row) => row.dataset.testid));
      // A device that has shown no chat yet: the earlier steps opened chats and this page keeps what it showed.
      await page.evaluate(() => localStorage.removeItem("lina-app:seen"));
      await openApp(page, wide ? "" : "#/talk", "&chats=demo");
      await page.getByTestId("nav-talk-0").waitFor();
      const order = await page.locator("[data-testid^=nav-talk-]").evaluateAll((rows) => rows.map((row) => row.dataset.testid));
      check(JSON.stringify(order) === JSON.stringify(["nav-talk-0", "nav-talk-2", "nav-talk-1"]), "the rows read " + JSON.stringify(order));
      const first = await dotted();
      check(JSON.stringify(first) === JSON.stringify(wide ? ["nav-talk-2"] : ["nav-talk-0", "nav-talk-2"]), "the dots read " + JSON.stringify(first));
      await page.getByTestId("nav-talk-2").getByRole("link").click();
      await page.getByTestId("agent-talk").waitFor();
      if (!wide) await page.getByTestId("chat-back").click();
      await waitFor(() => !document.querySelector("[data-testid=nav-talk-2] [data-testid=talk-unseen]"));
      await page.reload();
      await page.getByTestId("freshness-line").filter({ hasText: /^$/ }).waitFor({ state: "attached" });
      if (!wide && (await page.getByTestId("chat-back").count())) await page.getByTestId("chat-back").click();
      await page.getByTestId("nav-talk-0").waitFor();
      const after = await dotted();
      check(!after.includes("nav-talk-2"), "the dot came back after a reload: " + JSON.stringify(after));
      return "order " + order.join(" ") + "; dots " + first.join(" ") + " -> " + after.join(" ");
    });
    await step("the footer holds the Desk, the nodes and the settings in that order, and the nodes row opens the nodes screen", async () => {
      await openApp(page, "#/talk");
      const foot = page.getByTestId("sidebar-foot");
      const order = await foot.locator("li").evaluateAll((rows) => rows.map((row) => row.dataset.testid));
      check(JSON.stringify(order) === JSON.stringify(["nav-desk", "nav-nodes", "nav-settings"]), "the footer reads " + JSON.stringify(order));
      await foot.getByTestId("nav-nodes").getByRole("link").click();
      await page.getByTestId("screen-nodes").waitFor();
      check(new URL(page.url()).hash === "#/nodes", "the address is " + new URL(page.url()).hash);
      if (wide) check((await page.getByTestId("nav-nodes").getAttribute("class")).includes("is-current"), "the nodes row is not current");
      return order.join(" ") + "; " + new URL(page.url()).hash;
    });
  },

  async nodes(page, step) {
    const COMMAND = /^lina-node join http:\/\/127\.0\.0\.1:\d+ k7m2-p9x4$/;
    const rows = () => page.getByTestId("node-row");
    await step("the screen lists the work nodes: a connected one, and the failing tools named with what failed", async () => {
      await openApp(page, "#/nodes");
      await rows().first().waitFor();
      const lines = await rows().allInnerTexts();
      check(lines.length === 3, "the rows read " + JSON.stringify(lines));
      check(lines.some((line) => line.includes("연결됨 · 탐색 로그인 필요")) && lines.some((line) => line.includes("연결 끊김 · 글결 시간 초과")), "no row says what failed: " + JSON.stringify(lines));
      return lines.map((line) => line.replace(/\s+/g, " ")).join(" | ");
    });
    await step("a row opens the node's own page", async () => {
      await rows().first().getByRole("link").click();
      await page.getByTestId("setting-page").waitFor();
      check(new URL(page.url()).hash.startsWith("#/settings/device/"), "the address is " + new URL(page.url()).hash);
      await page.goBack();
      await page.getByTestId("screen-nodes").waitFor();
      return "back on #/nodes";
    });
    await step("a name a node already has is refused in words, and the sheet stays on the name", async () => {
      const taken = (await rows().first().locator(".title").innerText()).trim();
      await page.getByTestId("node-join").click();
      await page.getByRole("textbox", { name: "노드 이름" }).fill(taken);
      await page.getByTestId("node-invite").click();
      await waitCheck(page.getByTestId("write-error").filter({ hasText: "이미 참여한 이름" }).waitFor({ timeout: 3_000 }), "the refusal is not shown");
      check((await page.getByTestId("node-sheet").getAttribute("data-step")) === "naming" && (await page.getByTestId("node-command").count()) === 0, "the sheet left the name");
      await page.getByTestId("node-close").click();
      return "refused: " + taken;
    });
    await step("one button joins a node: the command with the code and its time, the node listed as waiting, then joined with what it measured", async () => {
      await page.getByTestId("node-join").click();
      await page.getByRole("textbox", { name: "노드 이름" }).fill("새 노드");
      await page.getByTestId("node-invite").click();
      await waitCheck(page.getByTestId("node-command").waitFor({ timeout: 3_000 }), "no command after the invite");
      const command = (await page.getByTestId("node-command").innerText()).trim();
      check(COMMAND.test(command), "the command reads " + command);
      check((await page.getByTestId("node-waiting").innerText()) === "참여 대기 · 10분 동안 유효", "the wait line reads " + (await page.getByTestId("node-waiting").innerText()));
      check((await page.getByTestId("node-copy").innerText()) === "복사", "no copy button");
      await waitCheck(rows().filter({ hasText: "새 노드" }).filter({ hasText: "참여 대기" }).waitFor({ timeout: 3_000 }), "the invited node is not listed as waiting");
      await page.getByTestId("node-sheet").and(page.locator("[data-step=joined]")).waitFor({ timeout: 10_000 });
      const measured = await page.getByTestId("node-measured").innerText();
      check(measured === "리눅스 · x86_64 · 프로세서 8개 · 메모리 16 GB · GPU 0개", "the node measured " + measured);
      await waitCheck(rows().filter({ hasText: "새 노드" }).filter({ hasText: "연결됨" }).waitFor({ timeout: 3_000 }), "the joined node is not listed as connected");
      const joined = await page.evaluate(() => window.__linaScene.devices.nodes.find((n) => n.name === "새 노드")?.joined);
      check(joined === true, "the record does not hold the node as joined");
      return command + "; " + measured;
    });
  },

  async talk(page, step) {
    await step("open a goal: its keeper and one way to the agent's chat, no talk box, field or history (lina-app#430)", async () => {
      await openApp(page, "#/items/G2");
      const goal = page.getByTestId("screen-goal");
      await goal.waitFor();
      const keeper = (await goal.getByTestId("item-keeper").innerText()).trim();
      check(/^\S+ 챙김$/.test(keeper), "the keeper reads " + keeper);
      const way = (await goal.getByTestId("item-chat").innerText()).trim();
      check(/^\S+와 대화 ›$/.test(way), "the way to the chat reads " + way);
      for (const testid of ["talk", "item-talk-history"]) check((await goal.getByTestId(testid).count()) === 0, "the goal draws " + testid);
      check((await goal.getByRole("textbox").count()) === 0, "the goal has a text field");
      const heads = (await page.locator(".detail .box-head").allInnerTexts()).map((head) => head.trim());
      check(!heads.includes("대화"), "the goal has a 대화 box: " + heads.join(", "));
      return keeper + "; " + way;
    });
    await step("the way opens the agent's chat at the goal's card", async () => {
      await page.getByTestId("screen-goal").getByTestId("item-chat").click();
      await page.getByTestId("agent-talk").waitFor();
      return new URL(page.url()).hash;
    });
  },

  // Every write control on the synthetic instance: what it changes on screen and in the page's copy of the record.
  async actions(page, step) {
    await step("an added to-do is a row, with no toast, and the record holds it", async () => {
      await openApp(page, "#/todos");
      const form = page.getByTestId("todo-quick-add");
      const field = form.getByRole("textbox", { name: "할 일", exact: true });
      const save = form.getByRole("button", { name: "저장", exact: true });
      check(await save.isDisabled(), "저장 is enabled with no text");
      await field.fill("영수증 정리");
      check(await save.isEnabled(), "저장 is disabled with a text");
      await save.click();
      await waitCheck(page.getByRole("button", { name: "영수증 정리 완료로 표시" }).waitFor({ timeout: 3_000 }), "the new row is not drawn");
      check((await field.inputValue()) === "", "the field kept its text");
      check((await page.getByTestId("toast").count()) === 0, "the add showed a toast");
      const rows = await page.evaluate(() => window.__linaScene.rows.filter((row) => row.title === "영수증 정리").map((row) => row.kind + " " + row.state));
      check(rows.length === 1 && rows[0] === "todo waiting", "the record holds " + JSON.stringify(rows));
      return "row 영수증 정리, record " + rows[0];
    });
  },

  async "phone-nav"(page, step) {
    const wide = page.viewportSize().width >= 900;
    const firstGoal = () => page.locator("[data-testid=goal-row] .row-button").first();
    if (wide) {
      await step("the split view shows the sidebar, the 할 일 list and a goal's panel side by side", async () => {
        await openApp(page, "#/todos");
        await firstGoal().click();
        await page.getByTestId("todo-panel").waitFor();
        check(await page.getByRole("navigation", { name: "메뉴" }).isVisible(), "no sidebar");
        check((await page.getByTestId("screen-todos").isVisible()) && (await page.getByTestId("todo-panel").isVisible()), "the list and the panel do not show together");
        return new URL(page.url()).hash;
      });
      await step("browser back closes the panel", async () => {
        await page.goBack();
        await page.waitForFunction(() => location.hash === "#/todos");
        check((await page.getByTestId("todo-panel").count()) === 0, "the panel is still drawn");
        return new URL(page.url()).hash;
      });
      return;
    }
    await step("the first screen is the chat list: no chat drawn, no menu, the to-do row and the agents", async () => {
      await openApp(page, "#/");
      check((await page.getByTestId("sidebar").isVisible()) && (await page.getByTestId("nav-todos").isVisible()), "the chat list is not the first screen");
      check((await page.getByTestId("agent-talk").count()) === 0, "a chat is drawn on the first screen");
      check((await page.getByTestId("menu").count()) === 0 && (await page.getByTestId("chat-back").count()) === 0, "a menu or a back control is drawn on the first screen");
      check((await page.locator(".large-title").count()) === 0, "a large title repeats the list");
      return "the list; " + new URL(page.url()).hash;
    });
    await step("a list row pushes the next screen; back names the screen it returns to; an item rises as a sheet over its list", async () => {
      await page.getByTestId("nav-todos").getByRole("link").click();
      await page.waitForFunction(() => location.hash === "#/todos");
      const back = (await page.getByTestId("back").innerText()).trim();
      check(back === "대화", "back reads " + back);
      await firstGoal().click();
      await page.waitForFunction(() => location.hash.startsWith("#/todos?detail="));
      await page.getByTestId("screen-goal").getByRole("link").first().click();
      await page.getByTestId("detail-frame").waitFor();
      // The detail is the one frame, a sheet over the list (lina-app#142): the list keeps its title and its back.
      const frame = await page.getByTestId("detail-frame").getAttribute("data-frame");
      check(frame === "sheet", "the item opens in " + frame);
      check((await title(page)) === "할 일", "the list under the sheet reads " + (await title(page)));
      const back2 = (await page.getByTestId("back").innerText()).trim();
      check(back2 === "할 일", "back over the sheet reads " + back2);
      return "Pesk → 할 일 → goal → item sheet";
    });
    await step("a real tap on the dimmed strip between the bar and the sheet closes the sheet", async () => {
      const frame = page.getByTestId("detail-frame");
      await finishAnimations(frame);
      const bar = await page.locator(".navbar").boundingBox();
      const sheet = await frame.boundingBox();
      const top = bar.y + bar.height;
      check(sheet.y - top >= 8, "the strip above the sheet is " + (sheet.y - top) + " px tall");
      const y = Math.round((top + sheet.y) / 2);
      // A pointer at the point the owner taps, not a call on the scrim (lina-app#184): whatever is drawn there takes it.
      const hit = await page.evaluate((y) => document.elementFromPoint(200, y)?.className ?? "", y);
      await page.mouse.click(200, y);
      await page.waitForFunction(() => location.hash.startsWith("#/todos?detail="), null, { timeout: 2000 }).catch(() => {});
      const hash = new URL(page.url()).hash;
      check(hash.startsWith("#/todos?detail="), "a tap at y " + y + " landed on " + JSON.stringify(hit) + " and left " + hash);
      check((await page.getByTestId("detail-frame").count()) === 0, "the sheet is still drawn after the tap");
      return "tap at y " + y + " (strip " + top + "-" + sheet.y + ") on " + JSON.stringify(hit) + " closed the sheet";
    });
    await step("the browser back button restores the screen and its scroll", async () => {
      await page.goBack();
      await page.waitForFunction(() => location.hash === "#/todos");
      check((await title(page)) === "할 일", "back did not restore the list");
      // A short window, so the list has something to scroll.
      await page.setViewportSize({ width: 390, height: 480 });
      await openApp(page, "#/todos");
      await page.evaluate(() => document.querySelector(".phone-main").scrollTo(0, 120));
      const before = await page.evaluate(() => document.querySelector(".phone-main").scrollTop);
      check(before === 120, "the list scrolled to " + before + ", not 120");
      await page.evaluate(() => document.querySelector("[data-testid=goal-row] .row-button").click());
      await page.waitForFunction(() => location.hash.startsWith("#/todos?detail="));
      await page.goBack();
      await page.waitForFunction(() => location.hash === "#/todos");
      const after = await page.evaluate(() => document.querySelector(".phone-main").scrollTop);
      check(after === before, "scroll " + after + " after back, " + before + " before");
      await page.setViewportSize({ width: 390, height: 844 });
      return "scroll kept at " + after;
    });
    await step("under reduced motion the screens swap at once", async () => {
      await page.emulateMedia({ reducedMotion: "reduce" });
      await openApp(page, "#/");
      await page.evaluate(() => {
        window.__nav = [];
        new MutationObserver(() => window.__nav.push(document.documentElement.dataset.nav ?? "")).observe(document.documentElement, { attributes: true, attributeFilter: ["data-nav"] });
      });
      await page.getByTestId("nav-todos").getByRole("link").click();
      await page.waitForFunction(() => location.hash === "#/todos");
      const nav = await page.evaluate(() => window.__nav);
      await page.emulateMedia({ reducedMotion: "no-preference" });
      check(nav.length === 0, "a slide ran under reduced motion: " + JSON.stringify(nav));
      return "no slide";
    });
    await step("in the installed app a swipe from the left edge goes back; not in a tab, not vertical, not on the first screen", async () => {
      const tab = await touchContext(page);
      const app = await touchContext(page);
      const countBacks = () => {
        window.__backs = 0;
        const back = history.back.bind(history);
        history.back = () => {
          window.__backs += 1;
          back();
        };
      };
      await tab.addInitScript(countBacks);
      await app.addInitScript(countBacks);
      await app.addInitScript(() => Object.defineProperty(navigator, "standalone", { value: true }));
      try {
        const results = [];
        const tryIt = async (context, hash, from, to) => {
          const touchPage = await context.newPage();
          await openApp(touchPage, hash);
          await swipe(touchPage, from, to);
          // The swipe goes back inside touchend, so a swipe that went back has called history.back by now.
          const backs = await touchPage.evaluate(() => window.__backs);
          const after = new URL(touchPage.url()).hash;
          await touchPage.close();
          return backs ? "back" : after;
        };
        await (async () => {
          const touchPage = await app.newPage();
          await openApp(touchPage, "#/");
          const root = new URL(touchPage.url()).hash;
          await touchPage.getByTestId("nav-todos").getByRole("link").click();
          // A person swipes once the push has slid in.
          await touchPage.waitForFunction(() => location.hash === "#/todos" && !document.documentElement.dataset.nav);
          await swipe(touchPage, { x: 6, y: 400 }, { x: 200, y: 410 });
          await touchPage.waitForFunction((hash) => location.hash === hash, root, { timeout: 5_000 }).catch(() => null);
          results.push(["installed, edge to the right", new URL(touchPage.url()).hash, root]);
          await touchPage.close();
        })();
        results.push(["installed, from the middle", await tryIt(app, "#/todos", { x: 120, y: 400 }, { x: 320, y: 410 }), "#/todos"]);
        results.push(["installed, mostly vertical", await tryIt(app, "#/todos", { x: 6, y: 300 }, { x: 60, y: 600 }), "#/todos"]);
        results.push(["installed, short", await tryIt(app, "#/todos", { x: 6, y: 400 }, { x: 50, y: 400 }), "#/todos"]);
        results.push(["installed, on the first screen", await tryIt(app, "#/", { x: 6, y: 400 }, { x: 200, y: 400 }), "#/"]);
        results.push(["browser tab, edge to the right", await tryIt(tab, "#/todos", { x: 6, y: 400 }, { x: 200, y: 410 }), "#/todos"]);
        const wrong = results.filter(([, got, want]) => got !== want);
        check(wrong.length === 0, wrong.map(([what, got, want]) => what + " ended on " + got + ", not " + want).join("; "));
        return results.map(([what, got]) => what + " -> " + got).join("; ");
      } finally {
        await tab.close();
        await app.close();
      }
    });
    await step("the bars keep clear of the status bar and the home indicator; a quiet strip draws nothing and the screen still clears the indicator", async () => {
      // Headless Chromium has no notch, so the driver sets the safe-area tokens the page reads from env().
      const notch = () =>
        page.evaluate(() => {
          document.documentElement.style.setProperty("--safe-top", "47px");
          document.documentElement.style.setProperty("--safe-bottom", "34px");
        });
      // A stream that cannot open says 연결 중: the strip shows that word above the home indicator.
      await openApp(page, "#/todos", "&live=down", "연결 중");
      await notch();
      const back = await page.getByTestId("back").evaluate((element) => element.getBoundingClientRect().top);
      const bar = await page.locator(".bottombar").evaluate((element) => {
        const line = element.querySelector("[data-testid=freshness]").getBoundingClientRect();
        return { viewport: innerHeight, lineBottom: line.bottom };
      });
      check(back >= 47, "the back control starts at " + back + " px, under a 47 px status bar");
      check(bar.lineBottom <= bar.viewport - 34, "the freshness line ends at " + bar.lineBottom + " px, under the home indicator");
      // All well: no strip at all (lina-app#187); the screen's own bottom padding keeps its end above the indicator.
      await openApp(page, "#/todos");
      await notch();
      const quiet = await page.evaluate(() => ({ strip: getComputedStyle(document.querySelector(".bottombar")).display, padding: parseFloat(getComputedStyle(document.querySelector(".phone-main")).paddingBottom) }));
      check(quiet.strip === "none", "a quiet strip is drawn: " + quiet.strip);
      check(quiet.padding >= 34 + 20, "the screen's bottom padding is " + quiet.padding + " px with a 34 px home indicator");
      return "back at " + back + " px, 연결 중 ends " + (bar.viewport - bar.lineBottom) + " px above the bottom; quiet: no strip, padding " + quiet.padding + " px";
    });
  },

  "talk-tab": async (page, step) => {
    const wide = page.viewportSize().width >= 900;
    const box = () => page.getByTestId("agent-talk");
    const agentsList = page.getByRole("list", { name: "에이전트", exact: true });
    await step("open the full app without a hash: the chat list shows, and on a wide window the first agent's chat beside it", async () => {
      await openApp(page, "");
      await agentsList.getByRole("link").first().waitFor({ state: "visible" });
      check((await agentsList.getByRole("link").count()) === 3, "agents listed: " + (await agentsList.getByRole("link").count()));
      if (wide) await box().waitFor({ state: "visible", timeout: 5_000 });
      else check((await box().count()) === 0, "a phone's first screen draws a chat");
      return `${new URL(page.url()).search}; ${await agentsList.getByRole("link").count()} agents; ${wide ? "chat open" : "no chat"}`;
    });
    await step("open an agent: the sidebar stays closed", async () => {
      await openApp(page, "", "&todos=delegated");
      await agentsList.locator('a[href="#/talk/ag-4"]').click();
      await box().waitFor({ state: "visible" });
      check((await page.getByTestId("agent-card").count()) === 0, "the work panel is beside the chat");
      check((await page.getByTestId("side-panel").count()) === 0, "a sidebar is open with nothing opened");
      return "ag-4, no work panel, no sidebar";
    });
    await step("the chat list: the agents by newest message, each with its first line, its running mark and its wait dot", async () => {
      await openApp(page, "#/talk");
      const rows = page.locator("[data-testid^=nav-talk-]");
      await rows.first().waitFor();
      check((await rows.count()) === 3, "the agents listed: " + (await rows.count()));
      const row = (index) => page.getByTestId("nav-talk-" + index);
      await row(0).getByTestId("talk-preview").waitFor({ timeout: 5_000 });
      const first = await text(row(0).getByTestId("talk-preview"));
      check(first === "변경 목록을 모으는 중이에요. 배포 순서는 답을 기다려요.", "the first row reads " + first);
      check((await row(1).getByTestId("talk-preview").count()) === 0, "a row with no message draws a second line");
      const previews = [first, ""];
      // A row is the name, a mark while one of its goals runs, a dot when that agent waits, and one line. No count sits on the name (lina-app#339).
      const running = [];
      const waits = [];
      const widths = [];
      for (let index = 0; index < 3; index += 1) {
        const one = rows.nth(index);
        check((await one.locator(".count").count()) === 0, "row " + index + " shows a bare number");
        check((await one.getByTestId("talk-stopped").count()) === 0, "row " + index + " shows a stopped count");
        const name = await one.locator("a").getAttribute("aria-label");
        const shown = (await one.getByTestId("talk-name-line").locator(".one-line").innerText()).trim();
        check(name === shown && !/진행 중|중단됨/.test(name), "row " + index + " is named " + name);
        check((await one.getByTestId("talk-wait").count()) === 1, "row " + index + " has no wait mark");
        running.push(await one.getByTestId("talk-running").count());
        waits.push(shown);
        const preview = one.getByTestId("talk-preview");
        if (await preview.count()) widths.push(Math.round((await preview.boundingBox()).width));
      }
      check(JSON.stringify(running) === JSON.stringify([1, 0, 1]), "the running marks read " + JSON.stringify(running));
      check(widths.length > 0 && Math.max(...widths) - Math.min(...widths) <= 1, "the last messages' widths differ: " + JSON.stringify(widths));
      // The sidebar carries no build string (lina-app#207).
      check(!(await page.getByTestId("sidebar").innerText()).includes(packageVersion()), "the sidebar shows the build string");
      return "3 agents; " + previews.join(" / ") + "; " + waits.join(", ") + "; running " + JSON.stringify(running);
    });
    await step("choose the first agent: its earlier turns, its mark and name once in the bar, no help line, no work panel", async () => {
      await page.locator("[data-testid=nav-talk-0] a").click();
      await settled(page);
      await box().getByTestId("talk-mine").first().waitFor({ timeout: 10_000 });
      const mine = await box().getByTestId("talk-mine").allInnerTexts();
      check(JSON.stringify(mine) === JSON.stringify(["어디까지 왔어요?"]), "the earlier turns read " + JSON.stringify(mine));
      // lina-app#191: the agent's mark and name are the screen's one title, in the bar, and the window repeats neither.
      const titles = page.getByTestId("screen-title");
      check((await titles.count()) === 1, "screen titles: " + (await titles.count()));
      const name = await text(titles);
      check((await page.locator(wide ? ".toolbar" : ".navbar").locator(".talk-head > .mark").count()) === 1, "the bar's title has no agent mark");
      check((await box().getByTestId("agent-talk-name").count()) === 0 && (await page.getByTestId("agent-talk-name").count()) === 1, "the name " + name + " is not once, in the bar");
      check(!(await page.locator("body").innerText()).includes("메신저 대화와 따로 남음"), "the help line still shows");
      check((await page.getByTestId("agent-card").count()) === 0, "the work panel is open");
      check((await page.getByTestId("card-pane").count()) === 0, "the right column is open");
      return new URL(page.url()).hash;
    });
    await step("send: the message on the right, the reply streams in on the left and stays", async () => {
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("오늘 어디까지 했어요?");
      await field.press("Enter");
      await box().getByTestId("talk-live").waitFor({ timeout: 5_000 });
      await box().getByTestId("talk-reply").last().filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      // The last piece of the reply draws before the turn ends: the dots go with its end, so wait for that, bounded.
      await waitCheck(box().getByTestId("talk-live").waitFor({ state: "detached", timeout: 3_000 }), "the live dot stayed");
      await turnOver(page);
      check((await field.inputValue()) === "", "the field kept " + (await field.inputValue()));
      return "reply: " + (await box().getByTestId("talk-reply").last().locator(".talk-bubble").innerText());
    });
    await step("a chat's look: a date between days, one mark and name per group of the agent's, and nothing beside 보내기 on an empty field", async () => {
      const days = await box().getByTestId("talk-day").allInnerTexts();
      check(JSON.stringify(days) === JSON.stringify(["어제", "오늘"]), "the dates read " + JSON.stringify(days));
      const groups = await box()
        .getByTestId("talk-group")
        .evaluateAll((all) => all.map((group) => ({ agent: group.classList.contains("is-agent"), marks: group.querySelectorAll(".mark").length, names: group.querySelectorAll("[data-testid=talk-name]").length, times: group.querySelectorAll("[data-testid=talk-time]").length })));
      check(groups.every((group) => group.times === 1 && group.marks === (group.agent ? 1 : 0) && group.names === (group.agent ? 1 : 0)), "the groups read " + JSON.stringify(groups));
      const turns = await box().locator(".agent-talk-turns").innerText();
      for (const word of ["글 입력 대기", "보내는 중", "답하는 중"]) check(!turns.includes(word), "the window reads " + word);
      const send = box().getByRole("button", { name: "보내기", exact: true });
      check((await send.innerText()).trim() === "" && (await send.isDisabled()), "보내기 is not a dim icon on an empty field");
      // An empty field says nothing beside 보내기 (lina-app#200), and with no turn going the line above it is no turn's.
      check((await box().getByTestId("send-why").count()) === 0, "a line is drawn beside 보내기");
      check(!/^(보내는 중|답하는 중)/.test(await text(box().getByTestId("doing-line"))), "a turn's word stays with no turn going");
      return groups.length + " groups under " + days.join(", ");
    });
    await step("Shift+Enter breaks a line and the field grows up to about 5 lines, then scrolls; Enter sends", async () => {
      const field = box().getByRole("textbox", { name: "메시지" });
      const one = (await field.boundingBox()).height;
      await field.fill("첫 줄");
      for (const line of ["둘째 줄", "셋째 줄"]) {
        await field.press("Shift+Enter");
        await field.pressSequentially(line);
      }
      const three = (await field.boundingBox()).height;
      check((await field.inputValue()) === "첫 줄\n둘째 줄\n셋째 줄", "the field holds " + JSON.stringify(await field.inputValue()));
      check(three > one + 20, "the field did not grow: " + one + " -> " + three + " px");
      for (const line of ["넷째 줄", "다섯째 줄", "여섯째 줄", "일곱째 줄", "여덟째 줄"]) {
        await field.press("Shift+Enter");
        await field.pressSequentially(line);
      }
      const eight = await field.evaluate((element) => ({ height: element.getBoundingClientRect().height, scroll: element.scrollHeight, client: element.clientHeight }));
      check(eight.height < (three / 3) * 6.5 && eight.scroll > eight.client, "8 lines: " + JSON.stringify(eight));
      await field.press("Enter");
      await box().getByTestId("talk-reply").nth(2).filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      // The turn ends after its last piece draws; the next step's send is refused until it does.
      await waitCheck(box().getByTestId("talk-live").waitFor({ state: "detached", timeout: 3_000 }), "the live dot stayed after the reply");
      await turnOver(page);
      const after = (await field.boundingBox()).height;
      check(Math.abs(after - one) < 2, "the empty field is " + after + " px, not " + one);
      return Math.round(one) + " -> " + Math.round(three) + " -> " + Math.round(eight.height) + " px; sent, back to " + Math.round(after);
    });
    await step("read up while a reply streams: the window stays put, 맨 아래로 shows and returns to the bottom", async () => {
      const size = page.viewportSize();
      await page.setViewportSize({ width: size.width, height: 480 });
      const scroller = wide ? box().locator(".agent-talk-turns") : page.locator(".phone-main");
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("하나 더 알려 주세요");
      await field.press("Enter");
      await box().getByTestId("talk-live").waitFor({ timeout: 5_000 });
      const gap = () => scroller.evaluate((element) => Math.round(element.scrollHeight - element.scrollTop - element.clientHeight));
      check((await gap()) <= 48, "the sent message did not go to the bottom: " + (await gap()) + " px from it");
      await scroller.evaluate((element) => element.scrollTo(0, 0));
      const jump = box().getByTestId("talk-jump");
      await jump.waitFor({ timeout: 3_000 });
      await box().getByTestId("talk-reply").last().filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      const top = await scroller.evaluate((element) => element.scrollTop);
      check(top === 0, "the reply pulled the window to " + top);
      const label = await jump.getAttribute("aria-label");
      await jump.click();
      await jump.waitFor({ state: "detached", timeout: 3_000 });
      check((await gap()) <= 48, "맨 아래로 left the window " + (await gap()) + " px from the bottom");
      await page.setViewportSize(size);
      return label + " -> at the bottom";
    });
    await step("a goal opened in 대화 is the agent's sidebar beside or over the window, and closing it returns to the plain conversation", async () => {
      const talk = new URL(page.url()).hash.split("?")[0].split("/").slice(0, 3).join("/");
      await openApp(page, talk + "/items/G1");
      const panel = page.getByTestId("side-panel");
      await panel.locator("article.detail .detail-title").filter({ hasText: "릴리스 노트 정리" }).waitFor({ timeout: 5_000 });
      const hash = new URL(page.url()).hash;
      check(hash === talk + "/items/G1", "the goal opened at " + hash);
      check((await box().isVisible()) && (await panel.getByTestId("side-back").count()) === 1, "the chat is hidden or the sidebar has no back");
      await panel.getByTestId("side-close").click();
      await panel.waitFor({ state: "detached", timeout: 5_000 });
      check(new URL(page.url()).hash === talk && (await box().isVisible()), "closing went to " + new URL(page.url()).hash);
      return hash + " -> " + talk;
    });
    if (!wide) {
      await step("phone: the field and 보내기 are 44 px tall, back is an icon named 뒤로, and the head stays in the bar while the window scrolls", async () => {
        const heights = await box().locator(".agent-talk-form textarea, .agent-talk-form button").evaluateAll((items) => items.map((item) => Math.round(item.getBoundingClientRect().height)));
        check(heights.every((height) => height >= 44), "heights " + heights.join(", "));
        const back = page.getByTestId("chat-back");
        check((await text(back)) === "" && (await back.getAttribute("aria-label")) === "뒤로", "back reads " + JSON.stringify(await text(back)) + " named " + (await back.getAttribute("aria-label")));
        const edge = await page.locator(".navbar").evaluate((bar) => getComputedStyle(bar).borderBottomStyle);
        check(edge === "solid", "the bar has no edge over the window: " + edge);
        const title = page.locator(".navbar").getByTestId("screen-title");
        const before = await title.boundingBox();
        // A scroll moves layout at once; the box read after it is the scrolled one.
        await page.locator(".phone-main").evaluate((main) => (main.scrollTop = 0));
        const after = await title.boundingBox();
        check(before && after && Math.round(before.y) === Math.round(after.y) && (await title.isVisible()), "the head moved with the window: " + JSON.stringify([before, after]));
        return heights.join(", ") + " px; head at y " + Math.round(after.y);
      });
      await step("phone: a conversation three screens long keeps the bar in place and draws no work panel", async () => {
        // Its own context with the service worker blocked: the app's worker passes reads past page.route.
        const context = await touchContext(page, { serviceWorkers: "block", storageState: keptTokenAt(page) });
        try {
          const own = await context.newPage();
          const { turns } = await serveScene(own);
          await own.goto("/app/#/talk/ag-1");
          await own.getByTestId("talk-reply").nth(turns - 1).waitFor({ timeout: 10_000 });
          check((await own.getByTestId("agent-card").count()) === 0, "the work panel is on the phone");
          const main = own.locator(".phone-main");
          const size = await main.evaluate((element) => ({ scroll: element.scrollHeight, client: element.clientHeight }));
          check(size.scroll >= 3 * size.client, "the conversation is " + size.scroll + " px in a " + size.client + " px window, under three screens");
          const head = () =>
            own.evaluate(() => {
              const bar = document.querySelector(".navbar").getBoundingClientRect();
              return { top: Math.round(bar.top), title: Boolean(document.querySelector(".navbar [data-testid=screen-title]")) };
            });
          const seen = {};
          await own.waitForFunction(() => {
            const element = document.querySelector(".phone-main");
            return element.scrollHeight - element.scrollTop - element.clientHeight < 2;
          });
          seen.end = await head();
          for (const [name, share] of [
            ["middle", 0.5],
            ["top", 0],
          ]) {
            await main.evaluate((element, at) => element.scrollTo(0, (element.scrollHeight - element.clientHeight) * at), share);
            seen[name] = await head();
          }
          for (const [name, look] of Object.entries(seen)) check(look.title && look.top === seen.end.top, "at the " + name + " the bar reads " + JSON.stringify(look));
          return turns + " replies, " + size.scroll + "/" + size.client + " px; bar stays";
        } finally {
          await context.close();
        }
      });
    }
    await step("pictures: an agent with avatar: true draws its picture in the bar; a picture that fails leaves the letter circle at the same size", async () => {
      // The synthetic scene's first agent has avatar: true; the core's route (lina#738) is served here, then made to fail.
      // Its own context with the service worker blocked: the app's worker passes reads past page.route.
      const context = await touchContext(page, { serviceWorkers: "block", storageState: keptTokenAt(page) });
      try {
        const own = await context.newPage();
        await serveScene(own, {}, (source) => {
          source.scene.agents.agents[0].avatar = true;
        });
        let answer = "picture";
        const picture = '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#7c4dff"/></svg>';
        await own.route("**/api/lina/agents/*/avatar", (route) =>
          answer === "picture" && route.request().url().includes("/agents/ag-1/") ? route.fulfill({ status: 200, contentType: "image/svg+xml", body: picture }) : route.fulfill({ status: 404, contentType: "application/json", body: '{"error":"not_found"}' }),
        );
        const mark = own.locator(wide ? ".toolbar" : ".navbar").locator(".talk-head > .mark");
        await own.goto("/app/#/talk/ag-1");
        await own.waitForFunction(() => document.querySelector(".talk-head > .mark img")?.naturalWidth > 0, null, { timeout: 5_000 });
        const shown = await mark.boundingBox();
        answer = "missing";
        await own.goto("about:blank");
        await own.goto("/app/#/talk/ag-1");
        await mark.waitFor();
        await own.waitForFunction(() => !document.querySelector(".talk-head > .mark img"), null, { timeout: 5_000 });
        const fallback = await mark.boundingBox();
        const letter = await text(mark);
        check(letter.length === 1, "the fallback circle reads " + JSON.stringify(letter));
        check(Math.round(shown.width) === Math.round(fallback.width) && Math.round(shown.height) === Math.round(fallback.height), "the mark changed size: " + JSON.stringify([shown, fallback]));
        await own.goto("about:blank");
        await own.goto("/app/#/talk/ag-2");
        await mark.waitFor();
        check((await mark.locator("img").count()) === 0, "an agent with no picture asked for one");
        return "picture " + Math.round(shown.width) + " px, fallback " + JSON.stringify(letter) + " " + Math.round(fallback.width) + " px";
      } finally {
        await context.close();
      }
    });
    await step("between turns one line above the field names an open goal, with 외 N개 for more, and opens the activity; no to-do strip (lina-app#467, #514)", async () => {
      const line = box().locator(".agent-talk-form > button[data-testid=doing-line]");
      const seen = [];
      for (const [agent, title, more] of [
        ["ag-1", "릴리스 노트 정리", ""],
        ["ag-3", "백업 주기 점검", "외 2개"],
      ]) {
        await openApp(page, "#/talk/" + agent);
        await line.waitFor();
        check((await page.locator("[data-testid=pinned-bar], .talk-strip").count()) === 0, agent + " draws a to-do strip");
        const read = { title: await text(line.locator(".doing-title")), status: (await line.locator(".doing-status").allInnerTexts()).join("").trim(), more: (await line.locator(".doing-more").allInnerTexts()).join("").trim() };
        // The goal's name, its progress once it has a plan (neither fixture goal has one), never the goal's sentence.
        check(read.title === title && read.status === "" && read.more === more, agent + "'s line reads " + JSON.stringify(read));
        // Inside the composer above the field, and under the turns: the thread at its end stops above the composer
        // (docs/design/chat.md), so the line covers no message.
        const edges = await box().evaluate((talk) => {
          const at = (selector) => talk.querySelector(selector).getBoundingClientRect();
          const last = talk.querySelector(".talk > li:last-child");
          return { form: at(".agent-talk-form").top, turns: last ? last.getBoundingClientRect().bottom : 0, top: at("[data-testid=doing-line]").top, bottom: at("[data-testid=doing-line]").bottom, field: at(".agent-talk-form textarea").top };
        });
        check(edges.top >= edges.form - 1 && edges.turns <= edges.form + 1 && edges.bottom <= edges.field + 1, agent + "'s line is not between the turns and the field: " + JSON.stringify(edges));
        seen.push([read.title, read.status, read.more].filter(Boolean).join(" "));
      }
      await line.click();
      const activity = page.getByTestId("side-panel");
      await activity.getByTestId("side-title").filter({ hasText: "활동" }).waitFor({ timeout: 5_000 });
      await activity.getByTestId("side-goal").filter({ hasText: "백업 주기 점검" }).waitFor();
      await openApp(page, "#/talk/ag-4", "&todos=delegated");
      await box().getByRole("textbox", { name: "메시지" }).waitFor();
      check((await box().getByTestId("doing-line").count()) === 0, "an agent with no open goal draws a line");
      return seen.join(" / ") + "; ag-4 has no line";
    });
    // lina-app#213: every text on the first screens of the three tabs, against what it is drawn on, from computed styles.
    await step("every text on the chat list's, the to-do list's and the settings' first screens reaches 4.5:1 (3:1 large), light and dark", async () => {
      const seen = [];
      for (const colorScheme of ["light", "dark"]) {
        await page.emulateMedia({ colorScheme });
        for (const [hash, drawn] of [["#/talk", "talk-preview"], ["#/todos", "todo-row"], ["#/settings", "row"]]) {
          await openApp(page, hash);
          await page.getByTestId(drawn).first().waitFor();
          // The current row's fill fades in (--motion): read the colours it settles on. The running mark's loop never ends.
          await page.evaluate(() => Promise.all(document.getAnimations().filter((animation) => animation.effect?.getComputedTiming().endTime !== Infinity).map((animation) => animation.finished.catch(() => undefined))));
          const nodes = await page.evaluate(readTextLayers);
          const failing = failingPairs(nodes).filter((pair) => !OPEN_CONTRAST.has(`${pair.text} on ${pair.surface}`));
          check(nodes.length > 10 && failing.length === 0, `${colorScheme} ${hash}, ${nodes.length} texts: ` + failing.map((pair) => `${pair.where} ${pair.text} on ${pair.surface} ${pair.ratio}:1 < ${pair.needs}:1`).join("; "));
          seen.push(`${colorScheme} ${hash} ${nodes.length}`);
        }
      }
      await page.emulateMedia({ colorScheme: "light" });
      return seen.join(", ") + " texts, none under but the open pairs";
    });
    await turnControls(page, step, { hash: "#/talk/ag-1", testid: "agent-talk", earlier: ["어디까지 왔어요?"], liveReplies: 2 });
    // lina#91: pictures and @ references. `&attached=demo` adds one earlier message of the owner with a picture and a reference.
    const drawnPictures = (count) => page.waitForFunction((n) => [...document.querySelectorAll("[data-testid=talk-picture]")].filter((img) => img.complete && img.naturalWidth > 0).length >= n, count, { timeout: 5_000 });
    await step("the history's message with a picture and a reference draws both, after a fresh load", async () => {
      await openApp(page, "#/talk/ag-1", "&attached=demo");
      const mine = box().getByTestId("talk-mine").filter({ hasText: "이 화면 좀 봐 주세요" });
      await mine.waitFor({ timeout: 10_000 });
      await waitCheck(drawnPictures(1), "the history's picture was not drawn");
      const chip = (await mine.getByTestId("talk-chip").innerText()).trim();
      check(chip === "docs/release-notes.md", "the history's chip reads " + chip);
      check(!(await mine.innerText()).includes("@"), "the message shows its reference as text");
      return "picture drawn, chip " + chip;
    });
    await step("attach a picture through the picker: a preview with a named remove button shows inside the composer, above the field", async () => {
      const chooser = page.waitForEvent("filechooser");
      await box().getByRole("button", { name: "사진 붙이기" }).click();
      await (await chooser).setFiles({ name: "화면.png", mimeType: "image/png", buffer: Buffer.from(PICTURE_PNG, "base64") });
      const preview = box().getByTestId("attach-picture");
      await preview.waitFor({ timeout: 5_000 });
      check((await preview.getByRole("button", { name: "사진 1 빼기" }).count()) === 1, "the preview has no remove button named 사진 1 빼기");
      const at = await page.evaluate(() => {
        const rect = (selector) => document.querySelector(selector).getBoundingClientRect();
        const form = rect(".agent-talk-form"), row = rect("[data-testid=attach-row]"), field = rect(".agent-talk-form textarea");
        return { inside: row.left >= form.left && row.right <= form.right && row.top >= form.top, above: row.bottom <= field.top + 1 };
      });
      check(at.inside && at.above, "the previews are not inside the composer above the field: " + JSON.stringify(at));
      return "one preview, inside the composer, above the field";
    });
    await step("type @: the list opens above the field; choosing a file adds a chip beside the preview and takes the @word out", async () => {
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("@release");
      const list = box().getByTestId("mention-list");
      await list.waitFor({ timeout: 5_000 });
      const above = await page.evaluate(() => document.querySelector("[data-testid=mention-list]").getBoundingClientRect().bottom <= document.querySelector(".agent-talk-form").getBoundingClientRect().top);
      check(above, "the list is not above the composer");
      await list.getByRole("option", { name: "docs/release-notes.md" }).click();
      check((await box().getByTestId("attach-chip").innerText()).trim() === "docs/release-notes.md", "the chip reads " + (await box().getByTestId("attach-chip").allInnerTexts()));
      check((await field.inputValue()) === "", "the field kept " + (await field.inputValue()));
      check((await box().getByTestId("mention-list").count()) === 0, "the list stayed open");
      return "chip docs/release-notes.md, field empty";
    });
    await step("send: the message shows its picture and its chip in the thread, and the composer's row is gone", async () => {
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("이 파일 봐 주세요");
      await box().getByRole("button", { name: "보내기" }).click();
      const mine = box().getByTestId("talk-mine").filter({ hasText: "이 파일 봐 주세요" });
      await mine.waitFor({ timeout: 5_000 });
      await waitCheck(drawnPictures(2), "the sent picture was not drawn");
      const chip = (await mine.getByTestId("talk-chip").innerText()).trim();
      check(chip === "docs/release-notes.md", "the sent chip reads " + chip);
      check((await box().getByTestId("attach-row").count()) === 0, "the composer kept its attachments row");
      await box().getByTestId("talk-reply").last().filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      await turnOver(page);
      return "sent with a picture and the chip " + chip;
    });
    // lina#32: `&talk=lost` takes the page's first send in full and gives it no answer, as a dropped link does.
    await step("a send nobody answered that the core had is found in the history: one message and its reply, no mark, no button", async () => {
      await openApp(page, "#/talk/ag-1", "&talk=arrived");
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("오늘 어디까지 했어요?");
      await field.press("Enter");
      await box().getByTestId("talk-reply").last().filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      const sent = await box().getByTestId("talk-mine").filter({ hasText: "오늘 어디까지 했어요?" }).count();
      check(sent === 1, "the message shows " + sent + " times");
      check((await box().getByTestId("talk-unsent").count()) === 0 && (await box().getByTestId("talk-resend").count()) === 0, "a mark or a button stayed");
      check((await box().getByTestId("talk-reply").count()) === 2, "the thread holds " + (await box().getByTestId("talk-reply").count()) + " replies");
      await turnOver(page);
      return "one message, its reply from the history, no mark";
    });
    await step("a send nobody answered stays in the thread marked 보내지 못함 with 다시 보내기, and the field stays free", async () => {
      await openApp(page, "#/talk/ag-1", "&talk=lost");
      const field = box().getByRole("textbox", { name: "메시지" });
      await field.fill("오늘 어디까지 했어요?");
      await field.press("Enter");
      const unsent = box().locator("[data-testid=talk-mine][data-state=unsent]");
      await unsent.waitFor({ timeout: 5_000 });
      check((await unsent.innerText()).includes("오늘 어디까지 했어요?"), "the unsent message lost its words");
      check((await unsent.getByText("보내지 못함").count()) === 1, "the mark 보내지 못함 is not drawn once");
      check((await unsent.getByRole("button", { name: "다시 보내기" }).count()) === 1, "no button named 다시 보내기");
      check((await field.inputValue()) === "" && (await field.isEditable()), "the field is not empty and free");
      check((await box().getByTestId("write-error").count()) === 0, "an error line stands beside the mark");
      return "one message marked 보내지 못함 with 다시 보내기, the field empty";
    });
    await step("send again: one message and its reply, no mark", async () => {
      await box().locator("[data-testid=talk-mine][data-state=unsent]").getByRole("button", { name: "다시 보내기" }).click();
      await box().getByTestId("talk-reply").last().filter({ hasText: "알려 드릴게요." }).waitFor({ timeout: 10_000 });
      const sent = await box().getByTestId("talk-mine").filter({ hasText: "오늘 어디까지 했어요?" }).count();
      check(sent === 1, "the message shows " + sent + " times");
      check((await box().getByTestId("talk-unsent").count()) === 0, "the mark stayed");
      check((await box().getByTestId("talk-reply").count()) === 2, "the thread holds " + (await box().getByTestId("talk-reply").count()) + " replies");
      await turnOver(page);
      return "one message, one reply, mark gone";
    });
  },

  // lina-app#293: an item's card in the chat, on the synthetic cards (`&cards=demo`): its row and marks, the ring, the
  // checkbox's pause, a question's tiles, the rest control, a typed answer, the folded line, the file strip and the
  // report row. The writes are read back from the record (window.__linaScene).
  "item-card": async (page, step) => {
    const card = (id) => page.locator(`[data-testid=item-card][data-item="${id}"]`);
    const row = (id) => page.evaluate((id) => window.__linaScene.rows.find((each) => each.id === id), id);
    const open = async () => {
      await openApp(page, "#/talk/ag-1", "&cards=demo");
      await card("c-ask-3").waitFor({ timeout: 10_000 });
    };
    const folded = async (id) => {
      await card(id).getByRole("group").waitFor({ state: "detached", timeout: 10_000 });
      return card(id).evaluate((element) => ({ folded: element.classList.contains("is-folded"), text: element.innerText.replace(/\s+/g, " ").trim(), size: getComputedStyle(element.querySelector(".item-card-title")).fontSize, check: element.querySelector(".item-card-mark").classList.contains("is-done") }));
    };
    await step("open the first agent's window on the cards: the row's frame, title and status line", async () => {
      await open();
      const look = await card("c-todo").evaluate((element) => {
        const style = (node) => getComputedStyle(node);
        const rowNode = element.querySelector(".item-card-row");
        const title = element.querySelector(".item-card-title");
        const status = element.querySelector(".item-card-status");
        const face = status.firstElementChild.getBoundingClientRect();
        const column = element.closest("[data-testid=agent-talk] .talk").getBoundingClientRect().width;
        return {
          width: Math.round(element.getBoundingClientRect().width), column: Math.round(column), border: `${style(element).borderTopWidth} ${style(element).borderTopStyle}`, radius: style(element).borderTopLeftRadius,
          padding: `${style(rowNode).paddingTop} ${style(rowNode).paddingLeft}`, gap: Math.round(title.getBoundingClientRect().left - element.querySelector(".item-card-mark").getBoundingClientRect().right),
          title: `${style(title).fontSize} ${style(title).fontWeight}`, status: style(status).fontSize, face: `${Math.round(face.width)}x${Math.round(face.height)}`, faceFirst: status.firstElementChild.classList.contains("mark"),
        };
      });
      check(look.width === Math.min(460, look.column) && look.border === "1px solid" && look.radius === "7px", `the card is ${look.width} px in a ${look.column} px column, ${look.border}, ${look.radius}`);
      check(look.padding === "13px 14px" && look.gap === 12 && look.title === "17px 600" && look.status === "14px" && look.face === "18x18" && look.faceFirst, "the row reads " + JSON.stringify(look));
      return JSON.stringify(look);
    });
    await step("read the marks: checkbox, question's circle, rings, done check; no chevron, count or time on a face", async () => {
      const marks = await page.evaluate(() => {
        const of = (id) => document.querySelector(`[data-testid=item-card][data-item="${id}"]`);
        const box = (node) => node.getBoundingClientRect();
        const style = (node) => getComputedStyle(node);
        const checkbox = of("c-todo").querySelector(".item-card-mark");
        const question = of("c-ask-1").querySelector(".item-card-mark");
        const ring = (id) => {
          const svg = of(id).querySelector(".item-card-ring");
          const fill = svg.querySelector(".item-card-ring-fill");
          return { size: `${Math.round(box(svg).width)}x${Math.round(box(svg).height)}`, part: fill ? Number(fill.getAttribute("stroke-dasharray").split(" ")[0]) : 0, stroke: fill ? style(fill).strokeWidth : style(svg.querySelector(".item-card-ring-track")).strokeWidth, colour: fill ? style(fill).stroke : null };
        };
        const faces = [...document.querySelectorAll("[data-testid=agent-talk] .talk-card")].map((node) => node.innerText.replace(/\s+/g, " ").trim());
        return {
          checkbox: { tag: checkbox.tagName, size: `${Math.round(box(checkbox).width)}x${Math.round(box(checkbox).height)}`, border: `${style(checkbox).borderTopWidth} ${style(checkbox).borderTopStyle}`, radius: style(checkbox).borderTopLeftRadius },
          question: { tag: question.tagName, size: `${Math.round(box(question).width)}x${Math.round(box(question).height)}`, border: `${style(question).borderTopWidth} ${style(question).borderTopStyle}`, focusable: question.tabIndex >= 0 },
          agentColour: style(document.querySelector("[data-testid=agent-talk] .item-card-status .mark")).backgroundColor,
          G6: ring("G6"), G7: ring("G7"), G8: ring("G8"),
          G8status: of("G8").querySelector(".item-card-status > .one-line").innerText.trim(),
          G9: { check: of("G9").querySelector(".item-card-mark").classList.contains("is-done"), size: Math.round(box(of("G9").querySelector(".item-card-mark")).width), struck: style(of("G9").querySelector(".item-card-title")).textDecorationLine, file: of("G9").querySelector(".item-card-file")?.innerText.trim(), divider: `${style(of("G9").querySelector(".item-card-file")).borderTopWidth} ${style(of("G9").querySelector(".item-card-file")).borderTopStyle}` },
          goalFaces: ["G6", "G7", "G8", "G9"].map((id) => of(id).innerText.replace(/\s+/g, " ").trim()),
          chevrons: document.querySelectorAll("[data-testid=agent-talk] .talk-card .disclosure, [data-testid=agent-talk] .talk-card svg.chevron").length,
          timed: faces.filter((face) => /\d+\s*(초|분|시간|일)\s*전|방금|업데이트|소요/.test(face)),
        };
      });
      check(marks.checkbox.tag === "BUTTON" && marks.checkbox.size === "26x26" && marks.checkbox.border === "2px solid" && marks.checkbox.radius === "50%", "the checkbox is " + JSON.stringify(marks.checkbox));
      check(marks.question.tag !== "BUTTON" && marks.question.size === "26x26" && marks.question.border === "2px dashed" && !marks.question.focusable, "the question's mark is " + JSON.stringify(marks.question));
      check(marks.G6.size === "28x28" && marks.G6.part === 0 && marks.G6.stroke === "4px", "the goal before its plan has the ring " + JSON.stringify(marks.G6));
      check(Math.abs(marks.G7.part - 1 / 3) < 0.01 && marks.G7.stroke === "4px" && marks.G7.colour === marks.agentColour, `the planned goal's ring is ${JSON.stringify(marks.G7)}, the agent's colour ${marks.agentColour}`);
      check(Math.abs(marks.G8.part - 1 / 3) < 0.01 && marks.G8status.startsWith("문제 생김 · "), `the stuck goal keeps its ring ${JSON.stringify(marks.G8)} and reads "${marks.G8status}"`);
      check(marks.G9.check && marks.G9.size === 26 && marks.G9.struck === "line-through" && marks.G9.file === "이사 체크리스트.pdf" && marks.G9.divider === "1px solid", "the done goal is " + JSON.stringify(marks.G9));
      check(marks.goalFaces.every((face) => !/\d/.test(face.replace(/\.pdf$/, ""))), "a goal's card shows a number: " + JSON.stringify(marks.goalFaces));
      check(marks.chevrons === 0 && marks.timed.length === 0, `chevrons ${marks.chevrons}; faces with a time: ${JSON.stringify(marks.timed)}`);
      return JSON.stringify(marks);
    });
    await step("read the questions: round chips in a row, the recommended one first, filled and starred, pictures two in a row, the rest control", async () => {
      const asks = await page.evaluate(() => {
        const of = (id) => document.querySelector(`[data-testid=item-card][data-item="${id}"]`);
        const style = (node) => getComputedStyle(node);
        const tiles = (id) => [...of(id).querySelectorAll(".item-card-tile")];
        const filled = (node) => style(node).backgroundColor !== style(of("c-ask-3").querySelector(".item-card-tile")).backgroundColor;
        const text = tiles("c-ask-1").map((node) => node.getBoundingClientRect());
        const pictures = tiles("c-ask-2").map((node) => node.getBoundingClientRect());
        const images = [...of("c-ask-2").querySelectorAll(".item-card-tile img")].map((node) => node.getBoundingClientRect());
        const title = of("c-ask-1").querySelector(".item-card-title");
        return {
          text: tiles("c-ask-1").map((node) => node.innerText.trim() + (filled(node) ? "*" : "")), radius: style(tiles("c-ask-1")[0]).borderTopLeftRadius,
          chipGap: Math.round(text[1].left - text[0].right), inRow: Math.round(text[0].top) === Math.round(text[1].top),
          starred: tiles("c-ask-1").map((node) => node.querySelector(".item-card-star") !== null && style(node.querySelector(".item-card-star")).display !== "none"),
          pictures: tiles("c-ask-2").map((node) => node.innerText.trim() + (filled(node) ? "*" : "")), pictureRow: Math.round(pictures[0].top) === Math.round(pictures[1].top), pictureGap: Math.round(pictures[1].left - pictures[0].right),
          pictureAbove: images.every((image, index) => image.bottom <= tiles("c-ask-2")[index].querySelector("span").getBoundingClientRect().top + 1), ratios: images.map((image) => Number((image.width / image.height).toFixed(2))),
          plain: tiles("c-ask-3").map((node) => node.innerText.trim() + (filled(node) ? "*" : "")),
          rest: ["c-ask-1", "c-ask-2", "c-ask-3"].filter((id) => [...of(id).querySelectorAll("button")].some((node) => node.innerText.trim() === "나머지는 추천대로")),
          status: ["c-todo", "c-ask-1", "c-ask-3"].map((id) => of(id).querySelector(".item-card-status > .one-line").innerText.trim()),
          titleCut: title.scrollHeight > title.clientHeight + 1 || style(title).whiteSpace === "nowrap",
          fields: document.querySelectorAll("[data-testid=agent-talk] .talk-card input, [data-testid=agent-talk] .talk-card textarea").length,
        };
      });
      check(JSON.stringify(asks.text) === JSON.stringify(["가족만*", "친구까지", "링크 받은 사람 모두"]) && asks.radius === "999px" && asks.chipGap === 8 && asks.inRow && JSON.stringify(asks.starred) === JSON.stringify([true, false, false]), "the text chips read " + JSON.stringify(asks));
      check(asks.pictures[0] === "바다*" && asks.pictures[1] === "산" && asks.pictureRow && asks.pictureGap === 10 && asks.pictureAbove && asks.ratios.every((ratio) => Math.abs(ratio - 4 / 3) < 0.02), "the picture tiles read " + JSON.stringify(asks));
      check(JSON.stringify(asks.plain) === JSON.stringify(["화요일 오전", "목요일 오후"]), "with no recommendation the tiles read " + JSON.stringify(asks.plain));
      check(JSON.stringify(asks.rest) === JSON.stringify(["c-ask-1", "c-ask-2"]), "the rest control sits under " + JSON.stringify(asks.rest));
      check(/^(오늘|\d+월 \d+일) · \S+/.test(asks.status[0]) && asks.status[1] === "가족 사진첩 정리" && asks.status[2] === asks.status[0].split(" · ")[1], "the status lines read " + JSON.stringify(asks.status));
      check(!asks.titleCut && asks.fields === 0, `the question's title is cut: ${asks.titleCut}; answer fields: ${asks.fields}`);
      return JSON.stringify(asks);
    });
    await step("tick the to-do and take it back within the pause: nothing is sent", async () => {
      const box = card("c-todo").getByRole("button", { name: "세탁소 옷 찾기 완료로 표시" });
      await box.click();
      const shown = { pressed: await box.getAttribute("aria-pressed"), struck: await card("c-todo").locator(".item-card-title").evaluate((node) => getComputedStyle(node).textDecorationLine) };
      await page.waitForTimeout(800);
      await box.click();
      await page.waitForTimeout(2_700);
      const record = await row("c-todo");
      check(shown.pressed === "true" && shown.struck === "line-through", "the tick did not show at once: " + JSON.stringify(shown));
      check((await box.getAttribute("aria-pressed")) === "false" && record.state === "waiting" && record.todo.answer === null, `after taking it back: pressed ${await box.getAttribute("aria-pressed")}, record ${record.state}, answer ${record.todo.answer}`);
      return `tick ${JSON.stringify(shown)}, taken back at 0.8 s; 3.5 s later the record is ${record.state}, answer ${record.todo.answer}`;
    });
    await step("tick the to-do and leave it: the answer goes after 2.5 s, the to-do is done and stays done", async () => {
      const node = await card("c-todo").elementHandle();
      await card("c-todo").getByRole("button", { name: "세탁소 옷 찾기 완료로 표시" }).click();
      await page.waitForTimeout(1_800);
      const before = await row("c-todo");
      await page.waitForFunction(() => window.__linaScene.rows.find((each) => each.id === "c-todo").state === "done", null, { timeout: 3_000 });
      const after = await row("c-todo");
      await card("c-todo").locator(".item-card-mark.is-done").waitFor({ timeout: 5_000 });
      const look = await card("c-todo").evaluate((element) => ({ mark: element.querySelector(".item-card-mark").tagName, struck: getComputedStyle(element.querySelector(".item-card-title")).textDecorationLine, controls: element.querySelectorAll(".item-card-row button").length }));
      check(before.state === "waiting" && before.todo.answer === null, `at 1.8 s the record is already ${before.state}`);
      check(after.todo.answer === "" && after.todo.answered_by === "person", "the answer recorded is " + JSON.stringify(after.todo.answer));
      check(look.mark === "SPAN" && look.struck === "line-through" && look.controls === 1 && (await node.evaluate((element) => element.isConnected)), "the done to-do reads " + JSON.stringify(look));
      await page.waitForTimeout(1_000);
      const later = await row("c-todo");
      check(later.state === "done", "the to-do reopened: " + later.state);
      return `at 1.8 s ${before.state}; then ${after.state} with answer ""; the mark a ${look.mark} check, the title struck, the same card in place; a second later still ${later.state}`;
    });
    await step("answer the text question by a tile: it folds in place to one line with the check", async () => {
      await card("c-ask-1").getByRole("button", { name: "친구까지", exact: true }).click();
      const look = await folded("c-ask-1");
      const record = await row("c-ask-1");
      check(record.todo.answer === "친구까지" && look.folded && look.check && look.size === "15px" && look.text === "가족 앨범을 누구까지 볼 수 있게 할까요? · 친구까지", `the record answers ${record.todo.answer}; the card reads ${JSON.stringify(look)}`);
      check((await card("c-ask-2").getByRole("button", { name: "나머지는 추천대로" }).count()) === 0, "the rest control stays with one question left on the goal");
      return `answer ${record.todo.answer}; ${JSON.stringify(look)}`;
    });
    await step("answer the question with no goal by a line typed in the chat", async () => {
      await page.getByRole("textbox", { name: "메시지" }).fill("화요일 오전이 좋아요");
      await page.getByRole("textbox", { name: "메시지" }).press("Enter");
      const look = await folded("c-ask-3");
      const record = await row("c-ask-3");
      check(record.todo.answer === "화요일 오전이 좋아요" && look.folded && look.check, `the record answers ${record.todo.answer}; the card reads ${JSON.stringify(look)}`);
      check((await page.getByTestId("agent-talk").getByTestId("write-error").count()) === 0 && !(await page.getByTestId("agent-talk").innerText()).includes("답을 받지 못함"), "the chat shows an error after the typed answer");
      return `answer ${record.todo.answer}; ${JSON.stringify(look)}`;
    });
    await step("answer the picture question by a tile", async () => {
      await card("c-ask-2").getByRole("button", { name: "산", exact: true }).click();
      const look = await folded("c-ask-2");
      const record = await row("c-ask-2");
      check(record.todo.answer.startsWith("![산](") && look.text.endsWith(" · 산") && look.folded, `the record answers ${record.todo.answer.slice(0, 12)}…; the card reads ${JSON.stringify(look)}`);
      return `answer ${record.todo.answer.slice(0, 12)}…; ${look.text}`;
    });
    await step("tap a goal's title: its detail opens in the agent's sidebar, and the browser's back closes it", async () => {
      await card("G7").getByRole("button", { name: "가족 사진첩 정리" }).click();
      await page.waitForFunction(() => location.hash === "#/talk/ag-1/items/G7");
      await page.getByTestId("side-panel").getByTestId("side-title").filter({ hasText: "목표" }).waitFor();
      await page.goBack();
      await page.getByTestId("side-panel").waitFor({ state: "detached" });
      await card("G9").waitFor();
      return "#/talk/ag-1/items/G7";
    });
    await step("tap the done goal's file strip: the file opens, not the goal's detail", async () => {
      await card("G9").getByRole("button", { name: "이사 체크리스트.pdf" }).click();
      await page.waitForFunction(() => /^#\/talk\/ag-1\/runs\/[^/]+\/%EC%9D%B4%EC%82%AC%20%EC%B2%B4%ED%81%AC%EB%A6%AC%EC%8A%A4%ED%8A%B8\.pdf$/.test(location.hash));
      const opened = await page.evaluate(() => location.hash);
      await page.getByTestId("side-panel").getByTestId("screen-file").getByText("이사 체크리스트.pdf").first().waitFor();
      await page.goBack();
      await card("G9").waitFor();
      return decodeURIComponent(opened);
    });
    await step("read and tap the report row: document mark, conclusion, the agent's action; it opens the report", async () => {
      const report = page.getByTestId("agent-talk").locator(".talk-card").getByTestId("report-card");
      const look = await report.evaluate((element) => ({ tag: element.tagName, title: element.querySelector(".item-card-title").innerText.trim(), status: element.querySelector(".item-card-status").innerText.replace(/\s+/g, " ").trim(), mark: Math.round(element.querySelector(".item-card-mark").getBoundingClientRect().width), face: element.querySelector(".item-card-status").firstElementChild.classList.contains("mark") }));
      check(look.tag === "A" && look.title === "차트, 흐름도, 확인 기록까지" && look.status.endsWith("읽어만 보시면 돼요.") && look.face && look.mark === 26, "the report row reads " + JSON.stringify(look));
      await report.click();
      await page.waitForFunction(() => location.hash === "#/talk/ag-1/reports/rep_5e1f0a7c2b90");
      return JSON.stringify(look);
    });
    await step("on a fresh scene, the rest control answers each open question of the goal with its recommendation", async () => {
      await open();
      await card("c-ask-1").getByRole("button", { name: "나머지는 추천대로" }).click();
      const [one, two] = [await folded("c-ask-1"), await folded("c-ask-2")];
      const [first, second, third] = [await row("c-ask-1"), await row("c-ask-2"), await row("c-ask-3")];
      check(first.todo.answer === "가족만" && second.todo.answer.startsWith("![바다](") && third.state === "waiting" && (await card("c-ask-3").getByRole("group").count()) === 1, `answers ${first.todo.answer}, ${second.todo.answer.slice(0, 12)}…, c-ask-3 ${third.state}`);
      check(one.folded && two.folded && two.text.endsWith(" · 바다"), `the cards read ${one.text} and ${two.text}`);
      const options = card("c-ask-3").getByRole("group").getByRole("button");
      check(await options.count() === 2 && await options.first().isEnabled() && await options.last().isEnabled(), "the question without a recommendation lost its options");
      check(await page.getByRole("button", { name: "나머지는 추천대로" }).count() === 0, "the bulk button remains after the answers");
      return `${one.text} / ${two.text}. Both options on c-ask-3 stay enabled. No bulk button remains.`;
    });
  },

  // lina-app#50, #83, #114: the report card in the chat, the inspector beside it or the sheet over it, the reading
  // layout, images, blocks, updates and history, on the synthetic reports (`&reports=demo`).
  async reports(page, step) {
    const wide = page.viewportSize().width >= 900;
    const LONG = "rep_5e1f0a7c2b90";
    const BROKEN = "rep_9c2e7f41d6a3";
    // The report opens in the agent's sidebar: beside the chat on a wide window, a sheet over it on a phone (lina-app#514).
    const viewer = () => page.getByTestId("side-panel");
    const heading = () => viewer().getByRole("heading", { level: 1 });
    await step("open the first agent's window: one card per report, its conclusion and the agent, no body and no time", async () => {
      await openApp(page, "#/talk/ag-1", "&reports=demo");
      const cards = page.getByTestId("agent-talk").getByTestId("report-card");
      await cards.nth(1).waitFor({ timeout: 10_000 });
      // The same row as an item's card (lina-app#293): the summary as the title, the agent's face and name under it.
      const lines = await cards.evaluateAll((nodes) => nodes.map((node) => [node.querySelector(".item-card-title").innerText.trim(), node.querySelector(".item-card-status > .one-line").innerText.trim()].join(" | ")));
      check(lines.length === 2 && lines[0] === "차트, 흐름도, 확인 기록까지 | Pesk" && lines[1] === "백업 세 곳의 상태 | Pesk", "the cards read " + JSON.stringify(lines));
      const words = await page.getByTestId("agent-talk").innerText();
      check(!words.includes("묶음별 변경") && !words.includes("[[report:"), "the chat holds the report's body or its reference line");
      return lines.join(" / ");
    });
    await step(wide ? "tap the card: the report opens beside the chat, which stays usable" : "tap the card: a sheet rises to about half the screen over the chat", async () => {
      await page.getByTestId("report-card").first().click();
      await heading().waitFor({ timeout: 10_000 });
      check((await text(heading())) === "가상 릴리스 변경 정리 · 중간 보고", "the viewer reads " + (await text(heading())));
      if (wide) {
        check(await page.getByRole("textbox", { name: "메시지" }).isVisible(), "the chat's field is hidden");
        // The chat is measured inside its own separator line (lina-app#274: a 360 px pane held 359.5 px of chat).
        const [chat, inspector] = await Promise.all([page.getByTestId("agent-talk").boundingBox(), viewer().boundingBox()]);
        check(chat.width >= 360 && inspector.x >= chat.x + chat.width - 1, "the chat is " + chat.width + " px beside the inspector at " + inspector.x);
        return "chat " + chat.width + " px, inspector " + inspector.width + " px";
      }
      // Measured once the sheet's rise has ended, not part way up.
      await finishAnimations(viewer());
      const sheet = await viewer().boundingBox();
      check((await viewer().getAttribute("data-height")) === "half" && sheet.y > 300 && sheet.y < 520, "the sheet starts at " + Math.round(sheet.y));
      return "sheet top " + Math.round(sheet.y);
    });
    await step(wide ? "drag the inspector's edge: it widens and the chat keeps its room" : "drag the sheet's bar up: it takes the whole screen", async () => {
      if (wide) {
        const edge = await page.getByTestId("side-resize").boundingBox();
        const before = Number(await page.getByTestId("side-resize").getAttribute("aria-valuenow"));
        await dragBy(page, page.getByTestId("side-resize"), -160, 0);
        const after = Number(await page.getByTestId("side-resize").getAttribute("aria-valuenow"));
        check(after > before + 100, "the width went " + before + " -> " + after);
        // Past its widest (lina-app#274): it stops where the chat keeps 360 px inside its line, and says so.
        await dragBy(page, page.getByTestId("side-resize"), -900, 0);
        const separator = await page.getByTestId("side-resize").evaluate((element) => ({ now: Number(element.getAttribute("aria-valuenow")), max: Number(element.getAttribute("aria-valuemax")), min: Number(element.getAttribute("aria-valuemin")) }));
        const [chat, drawn] = await Promise.all([page.getByTestId("agent-talk").boundingBox(), viewer().boundingBox()]);
        check(separator.max >= separator.min && separator.now === separator.max && Math.abs(drawn.width - separator.max) < 0.5 && chat.width >= 360, "at its widest " + JSON.stringify(separator) + ", inspector " + drawn.width + " px, chat " + chat.width + " px");
        // Back to where the first drag left it, so the steps after read the width they always have.
        const widestEdge = await page.getByTestId("side-resize").boundingBox();
        await dragBy(page, page.getByTestId("side-resize"), edge.x - widestEdge.x - 160, 0);
        const restored = Number(await page.getByTestId("side-resize").getAttribute("aria-valuenow"));
        check(Math.abs(restored - after) <= 1, "back from its widest the width is " + restored + ", not " + after);
        // A window narrowed under it: the inspector gives way so the chat keeps its 360 px, and takes its width back after.
        const size = page.viewportSize();
        await page.setViewportSize({ width: 1100, height: size.height });
        await page.waitForFunction((width) => Number(document.querySelector("[data-testid=side-resize]").getAttribute("aria-valuenow")) < width, restored);
        const narrowed = await page.getByTestId("side-resize").evaluate((element) => ({ now: Number(element.getAttribute("aria-valuenow")), max: Number(element.getAttribute("aria-valuemax")) }));
        const narrowChat = await page.getByTestId("agent-talk").boundingBox();
        check(narrowed.now === narrowed.max && narrowChat.width >= 360, "at 1100 " + JSON.stringify(narrowed) + ", chat " + narrowChat.width + " px");
        // Too narrow for the chat's 360 px, its line and the inspector's 320 px (lina-app#274): at 920 the sidebar is the
        // narrow screen's sheet over a window that stays wide; 닫기 leaves the chat and the kept width as they were; at
        // 930 the inspector stands again at its narrowest.
        const frame = page.getByTestId("side-panel");
        const asSheet = async (at) => {
          await page.waitForFunction(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-form") === "sheet");
          await finishAnimations(frame);
          const look = await page.evaluate(() => ({ frame: document.querySelector("[data-testid=side-panel]")?.getAttribute("data-form"), height: document.querySelector("[data-testid=side-panel]")?.getAttribute("data-height"), inspector: Boolean(document.querySelector("[data-testid=side-resize]")), wide: Boolean(document.querySelector("[data-layout=wide]")), overflow: document.documentElement.scrollWidth - document.documentElement.clientWidth }));
          check(look.frame === "sheet" && look.height === "half" && !look.inspector && look.wide && look.overflow === 0, "at " + at + " " + JSON.stringify(look));
          return look;
        };
        await page.setViewportSize({ width: 920, height: size.height });
        await asSheet(920);
        await frame.getByTestId("side-close").click();
        await frame.waitFor({ state: "detached" });
        const stored = await page.evaluate(() => localStorage.getItem("lina.report.width"));
        check(new URL(page.url()).hash === "#/talk/ag-1" && stored === String(restored), "closed at 920: " + page.url() + ", kept " + stored);
        await page.getByTestId("report-card").first().click();
        await asSheet(920);
        await page.setViewportSize({ width: 930, height: size.height });
        await page.getByTestId("side-resize").waitFor();
        const narrowest = await page.getByTestId("side-resize").evaluate((element) => Number(element.getAttribute("aria-valuenow")));
        const chat921 = await page.getByTestId("agent-talk").boundingBox();
        check(narrowest >= 320 && narrowest <= 340 && chat921.width >= 360 && (await frame.getAttribute("data-form")) === "aside", "at 930 the inspector is " + narrowest + " px, chat " + chat921.width + " px");
        await page.setViewportSize(size);
        await page.waitForFunction((width) => Number(document.querySelector("[data-testid=side-resize]").getAttribute("aria-valuenow")) === width, restored);
        return before + " -> " + after + " px; widest " + separator.max + " px, chat " + chat.width + " px; back to " + restored + "; at 1100 " + narrowed.now + " px, chat " + narrowChat.width + " px; at 920 the sheet, closed and reopened; at 930 the inspector at " + narrowest + " px, chat " + chat921.width + " px";
      }
      const bar = await page.getByTestId("side-grab").boundingBox();
      await page.mouse.move(bar.x + 40, bar.y + bar.height / 2);
      await page.mouse.down();
      await page.mouse.move(bar.x + 40, bar.y - 250, { steps: 8 });
      await page.mouse.up();
      await page.waitForFunction(() => document.querySelector("[data-testid=side-panel]")?.getAttribute("data-height") === "full");
      return "full";
    });
    await step("tap the wide image: it opens large; next and previous stay inside the report's three images", async () => {
      await viewer().locator(".report-image").first().click();
      const box = page.getByTestId("report-lightbox");
      const count = () => text(box.getByTestId("report-lightbox-count"));
      check((await count()) === "1 / 3", "the lightbox opened at " + (await count()));
      await box.getByRole("button", { name: "다음 그림" }).click();
      await box.getByRole("button", { name: "다음 그림" }).click();
      check((await count()) === "3 / 3" && (await box.getByRole("button", { name: "다음 그림" }).isDisabled()), "next stopped at " + (await count()));
      await box.getByRole("button", { name: "이전 그림" }).click();
      check((await count()) === "2 / 3", "previous went to " + (await count()));
      // It covers the whole window, above the app's bars (lina-app#274).
      const size = page.viewportSize();
      const rect = await box.boundingBox();
      const top = await page.evaluate(() => Boolean(document.elementFromPoint(window.innerWidth / 2, 20)?.closest("[data-testid=report-lightbox]")));
      check(rect.x === 0 && rect.y === 0 && Math.round(rect.width) === size.width && Math.round(rect.height) === size.height && top, "the large image covers " + JSON.stringify(rect) + ", on top " + top);
      await box.getByRole("button", { name: "닫기" }).click();
      const outside = await viewer().getByTestId("report-image-outside").count();
      check(outside === 1, "outside images shown as notes: " + outside);
      return "1/3 -> 3/3 -> 2/3, one outside image refused";
    });
    await step("the agent edits the report: it updates in place with a small mark; its versions open from the viewer", async () => {
      await page.evaluate((id) => window.__linaReportElsewhere.edit(id), LONG);
      await viewer().getByTestId("report-updated").waitFor({ timeout: 10_000 });
      check((await viewer().getByTestId("report").getAttribute("data-version")) === "4", "the viewer shows v" + (await viewer().getByTestId("report").getAttribute("data-version")));
      await viewer().getByTestId("report-history").click();
      const versions = await viewer().getByTestId("report-versions").locator(".report-version-n").allInnerTexts();
      check(JSON.stringify(versions) === JSON.stringify(["v4", "v3", "v2", "v1"]), "the versions read " + JSON.stringify(versions));
      const v1At = await viewer().getByTestId("report-versions").locator(".report-version-at").last().innerText();
      await viewer().getByTestId("report-versions").getByRole("button").last().click();
      await viewer().getByTestId("report-older").waitFor({ timeout: 5_000 });
      const shownAt = await viewer().getByTestId("report-time").getAttribute("title");
      check(shownAt === v1At.trim(), "v1's head reads " + shownAt + ", its version line " + v1At);
      await viewer().getByTestId("report-older").getByRole("button", { name: "최신 보기" }).click();
      await viewer().getByTestId("report-older").waitFor({ state: "detached", timeout: 5_000 });
      return "v4 with the mark; v1 opened and back";
    });
    await step("only the report's images change: the open viewer redraws them at the same version", async () => {
      const first = viewer().locator(".report-body img").first();
      const before = await first.getAttribute("src");
      const version = await viewer().getByTestId("report").getAttribute("data-version");
      await page.evaluate((id) => window.__linaReportElsewhere.images(id), LONG);
      await page.waitForFunction(([selector, old]) => document.querySelector(selector)?.getAttribute("src") !== old, ["[data-testid=side-panel]" + " .report-body img", before], { timeout: 10_000 });
      const after = await first.getAttribute("src");
      check(decodeURIComponent(after ?? "").includes("교체 1"), "the first image is not the replaced one");
      check((await viewer().getByTestId("report").getAttribute("data-version")) === version, "the version moved from " + version);
      return "image redrawn at v" + version;
    });
    await step("맞춤 fits the whole diagram in its box; minus stops at the smallest step", async () => {
      const figure = viewer().locator(".report-diagram");
      await figure.scrollIntoViewIfNeeded();
      await figure.locator(".report-diagram-box svg").waitFor({ timeout: 10_000 });
      await figure.getByRole("button", { name: "맞춤" }).click();
      const fit = await figure.evaluate((element) => {
        const box = element.querySelector(".report-diagram-box").getBoundingClientRect();
        const svg = element.querySelector(".report-diagram-box svg").getBoundingClientRect();
        return { inside: svg.left >= box.left - 0.5 && svg.right <= box.right + 0.5, zoom: element.querySelector("[data-testid=diagram-zoom]").textContent, minus: element.querySelector('button[aria-label="축소"]').disabled };
      });
      check(fit.inside && fit.minus, "at 맞춤 " + JSON.stringify(fit));
      if (!wide) return "맞춤 " + fit.zoom + ", inside its box, minus disabled";
      // The inspector narrowed: 맞춤 is the fit of the box as it is now (lina-app#274).
      await page.getByTestId("side-resize").focus();
      for (let press = 0; press < 4; press += 1) await page.keyboard.press("ArrowRight");
      await figure.getByRole("button", { name: "맞춤" }).click();
      const narrow = await figure.evaluate((element) => {
        const box = element.querySelector(".report-diagram-box").getBoundingClientRect();
        const svg = element.querySelector(".report-diagram-box svg").getBoundingClientRect();
        return { inside: svg.right <= box.right + 0.5 && svg.left >= box.left - 0.5, zoom: element.querySelector("[data-testid=diagram-zoom]").textContent };
      });
      check(narrow.inside && narrow.zoom !== fit.zoom, "at 맞춤 after narrowing " + JSON.stringify(narrow) + ", before " + fit.zoom);
      return "맞춤 " + fit.zoom + " then " + narrow.zoom + " after narrowing, inside its box, minus disabled";
    });
    await step("Escape closes the large image first, then the viewer", async () => {
      await viewer().locator(".report-image").first().click();
      await page.getByTestId("report-lightbox").waitFor();
      await page.keyboard.press("Escape");
      await page.getByTestId("report-lightbox").waitFor({ state: "detached" });
      check(await viewer().isVisible(), "the viewer closed with the large image");
      await page.keyboard.press("Escape");
      await viewer().waitFor({ state: "detached", timeout: 5_000 });
      return "image, then viewer; " + new URL(page.url()).hash;
    });
    await step("open a report whose images sit only inside blocks: each is drawn, none stays loading", async () => {
      await openApp(page, "#/reports/rep_3a7c0e5f9b21", "&reports=demo");
      const view = wide ? page.getByTestId("detail-pane") : page.getByTestId("detail-frame");
      await view.locator(".report-body img").nth(2).waitFor({ state: "attached", timeout: 10_000 });
      const placed = await view.locator(".report-body img").evaluateAll((images) => images.map((image) => (image.closest("details") ? "fold" : image.closest(".report-callout") ? "callout" : image.closest("td") ? "cell" : "body")));
      const loading = await view.getByTestId("report-image-loading").count();
      check(JSON.stringify(placed) === JSON.stringify(["fold", "callout", "cell"]) && loading === 0, "images " + JSON.stringify(placed) + ", loading " + loading);
      const failed = await view.getByTestId("report-image-failed").allInnerTexts();
      check(failed.length === 1 && failed[0].includes("그림을 불러오지 못함"), "the image the core does not give reads " + JSON.stringify(failed));
      return placed.join(", ") + "; one image not given";
    });
    await step("a late first image does not move the large image open on the third", async () => {
      await openApp(page, "#/reports/rep_6c1e8d3f5a27", "&reports=demo");
      const view = wide ? page.getByTestId("detail-pane") : page.getByTestId("detail-frame");
      await view.locator(".report-body img").nth(1).waitFor({ state: "attached", timeout: 10_000 });
      check((await view.getByTestId("report-image-loading").count()) === 1, "the first image is not still loading");
      await view.getByRole("button", { name: "그림 크게 보기: 셋째 그림" }).click();
      const box = page.getByTestId("report-lightbox");
      const read = async () => [await text(box.locator(".report-lightbox-caption")), await text(box.getByTestId("report-lightbox-count"))];
      const before = await read();
      await view.locator(".report-body img").nth(2).waitFor({ state: "attached", timeout: 10_000 });
      const after = await read();
      check(JSON.stringify(before) === JSON.stringify(["셋째 그림", "2 / 2"]) && JSON.stringify(after) === JSON.stringify(["셋째 그림", "3 / 3"]), "the large image read " + JSON.stringify(before) + " then " + JSON.stringify(after));
      await page.keyboard.press("Escape");
      return before.join(" ") + " -> " + after.join(" ");
    });
    await step("a share chart with a negative value is refused with its source; bar and line draw theirs", async () => {
      await openApp(page, "#/reports/rep_7d4b2e9a1c06", "&reports=demo");
      const view = wide ? page.getByTestId("detail-pane") : page.getByTestId("detail-frame");
      await view.getByTestId("report-block-broken").nth(1).waitFor({ timeout: 10_000 });
      const errors = await view.getByTestId("report-block-broken").locator(".report-block-error").allInnerTexts();
      const kinds = await view.locator(".chart").evaluateAll((charts) => charts.map((chart) => chart.getAttribute("data-kind")));
      check(errors.length === 2 && errors.every((line) => line.includes("비율 차트에 음수 값")) && JSON.stringify(kinds) === JSON.stringify(["bar", "line"]), "errors " + JSON.stringify(errors) + ", charts " + JSON.stringify(kinds));
      return errors.join(" | ") + "; drawn " + kinds.join(", ");
    });
    await step("open a report of broken blocks: each shows its source and one error line", async () => {
      await openApp(page, "#/reports/" + BROKEN, "&reports=demo");
      const broken = (wide ? page.getByTestId("detail-pane") : page.getByTestId("detail-frame")).getByTestId("report-block-broken");
      await broken.nth(5).waitFor({ timeout: 10_000 });
      const errors = await broken.locator(".report-block-error").allInnerTexts();
      const sources = await broken.locator("pre").count();
      check(errors.length === 6 && sources === 6, "broken blocks " + errors.length + ", sources " + sources);
      return errors.join(" | ");
    });
  },

  async install(page, step) {
    await step("open the app", async () => {
      await openApp(page, "#/");
      return "opened";
    });
    await step("read the web app manifest", async () => {
      const href = await page.locator('link[rel="manifest"]').getAttribute("href");
      check(href === "/app/manifest.webmanifest", "the page links the manifest at " + href);
      const manifest = await (await page.request.get(href)).json();
      check(manifest.display === "standalone", "manifest display is " + manifest.display);
      for (const icon of manifest.icons) {
        const status = (await page.request.get(new URL(icon.src, "http://x" + href).pathname)).status();
        check(status === 200, "icon " + icon.src + " returned " + status);
      }
      return manifest.name + ", display " + manifest.display + ", " + manifest.icons.length + " icons";
    });
    await step("read the Home Screen icon", async () => {
      const href = await page.locator('link[rel="apple-touch-icon"]').getAttribute("href");
      const status = (await page.request.get(href)).status();
      check(status === 200, "apple-touch-icon returned " + status);
      return href + " 200";
    });
    await step("reload and wait for the service worker", async () => {
      await page.reload();
      await page.waitForFunction(async () => Boolean((await navigator.serviceWorker.getRegistration())?.active), null, { timeout: 15_000 });
      return "service worker active";
    });
  },
};

function featureFiles() {
  return readdirSync(featuresDir)
    .filter((name) => name.endsWith(".md") && name !== "README.md")
    .map((name) => name.slice(0, -3))
    .sort();
}

function mapDrift() {
  const drift = [];
  const files = featureFiles();
  const index = readFileSync(path.join(featuresDir, "README.md"), "utf8");
  const linked = [...index.matchAll(/\]\(\.\/([\w-]+)\.md\)/g)].map((match) => match[1]);
  for (const id of files) {
    if (!linked.includes(id)) drift.push(`${id}.md is not listed in features/README.md`);
    if (!drivers[id]) drift.push(`${id}.md has no driver in scripts/verify.mjs`);
    const body = readFileSync(path.join(featuresDir, `${id}.md`), "utf8");
    const h2s = [...body.matchAll(/^## (.+)$/gm)].map((match) => match[1].trim());
    if (JSON.stringify(h2s) !== JSON.stringify(H2S)) drift.push(`${id}.md sections are [${h2s.join(", ")}], expected [${H2S.join(", ")}]`);
  }
  for (const id of linked) if (!files.includes(id)) drift.push(`features/README.md links ${id}.md, which does not exist`);
  for (const id of Object.keys(drivers)) if (!files.includes(id)) drift.push(`driver ${id} has no feature file`);
  return drift;
}

function map() {
  const drift = mapDrift();
  for (const line of drift) log(`map drift: ${line}`);
  log(drift.length ? `${drift.length} map drift finding(s)` : `map ok: ${featureFiles().join(", ")}`);
  if (drift.length) process.exit(1);
}

async function drive(args) {
  const state = readState();
  const all = args.includes("--all");
  const ids = all ? featureFiles() : args.filter((arg) => !arg.startsWith("--"));
  if (!ids.length) fail("name one or more feature ids, or --all");
  for (const id of ids) if (!drivers[id]) fail(`no driver for feature "${id}"; known: ${Object.keys(drivers).join(", ")}`);

  const chromium = await loadChromium();
  const browser = await chromium.launch();
  const results = [];
  try {
    for (const id of ids) {
      for (const width of WIDTHS) {
        const dir = path.join(evidenceRoot, id);
        mkdirSync(dir, { recursive: true });
        const context = await browser.newContext({ baseURL: state.url, viewport: { width, height: width > 600 ? 800 : 844 }, deviceScaleFactor: 1 });
        const page = await context.newPage();
        const steps = [];
        let defect = null;
        const step = async (action, run) => {
          if (defect) return;
          try {
            steps.push({ action, result: await run(), ok: true });
          } catch (error) {
            defect = `${action}: ${error.message}`;
            steps.push({ action, result: error.message, ok: false });
          }
        };
        await drivers[id](page, step);
        const stem = path.join(dir, `${id}-${width}`);
        await page.screenshot({ path: `${stem}.png`, fullPage: true });
        writeFileSync(`${stem}.aria.yml`, `${await page.locator("body").ariaSnapshot()}\n`);
        const result = { feature: id, width, url: state.url, version: state.version, revision: state.revision, at: new Date().toISOString(), ok: !defect, defect, steps };
        writeFileSync(`${stem}.json`, `${JSON.stringify(result, null, 2)}\n`);
        results.push(result);
        await context.close();
        log(`${defect ? "DEFECT" : "ok"} ${id} @${width}: ${defect ?? `${steps.length} steps`} -> ${path.relative(repo, stem)}.{png,aria.yml,json}`);
      }
    }
  } finally {
    await browser.close();
  }

  const drift = mapDrift();
  for (const line of drift) log(`map drift: ${line}`);
  const defects = results.filter((result) => !result.ok);
  if (process.env.GITHUB_STEP_SUMMARY) {
    const lines = ["## Browser QA (scripted part)", "", `Run ${runId}, ${state.url}, revision ${state.revision}.`, "", "### Defects", ""];
    lines.push(...(defects.length ? defects.map((result) => `- \`${result.feature}\` at ${result.width}: ${result.defect}`) : ["- none"]));
    lines.push("", "### Map drift", "", ...(drift.length ? drift.map((line) => `- ${line}`) : ["- none"]), "");
    lines.push("Confirmed Done when items and suggestions come from the agent's QA run (see .agents/skills/verify-lina-app/SKILL.md).", "");
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, lines.join("\n"));
  }
  if (defects.length) process.exit(1);
}

// Run as a command; imported (a spec reading rowLines), it does nothing.
if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [command, ...rest] = process.argv.slice(2);
  const commands = { launch, doctor, drive, map, cleanup };
  if (!commands[command]) fail(`usage: verify.mjs launch [--no-build] | doctor | drive <feature-id>... | drive --all | map | cleanup`);
  await commands[command](rest);
}
