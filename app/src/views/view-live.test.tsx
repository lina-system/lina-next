// lina#25 against a real #26 core: the app's screen and HTTP client on a core started over a forge from the #26 seed
// script (two views, no agent made them). Runs only when LINA25_CORE (the core's base URL) and LINA25_DIR (the folder
// that holds forge/inbox.git) are set; every call and answer goes to LINA25_DIR/calls.jsonl.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { act, cleanup, configure, fireEvent, render, screen, waitFor, within } from "@testing-library/preact";
import { afterEach, describe, expect, test } from "vitest";
import { applyAccess } from "./access-model";
import { HttpSource } from "../data/http-source";
import { VIEW_WORD } from "../words";
import { ViewScreen, type ViewHost } from "./view";

const CORE = process.env.LINA25_CORE ?? "", DIR = process.env.LINA25_DIR ?? "", TOKEN = "synthetic-app-token";
const OWNER = "100.64.0.1", STRANGER = "100.64.0.2";
const QUEUE = "view_7c2e91a04b6d", COMPARE = "view_3f9a1c20b7de";
const GOAL = "0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70";
const ITEMS = "views/view_7c2e91a04b6d/data/items.json", PICK = `${GOAL}/view_3f9a1c20b7de/data/pick.json`;

/** The network between the screen and the core: who the device is, and the next requests or answers that get lost. */
const net = { from: OWNER as string | null, drop: 0, lose: 0 };
type Call = { method: string; path: string; from: string | null; body: unknown; status: number | "dropped"; answer: unknown; lost?: boolean };
const calls: Call[] = [];
const keep = (c: Call) => { calls.push(c); fs.appendFileSync(path.join(DIR, "calls.jsonl"), `${JSON.stringify({ case: current, ...c })}\n`); };
let current = "";

const wire = (async (input: string, init?: RequestInit) => {
  const headers = new Headers(init?.headers);
  headers.set("X-Lina-Client", "web");
  if (net.from) headers.set("X-Forwarded-For", net.from);
  const method = init?.method ?? "GET", body = init?.body ? JSON.parse(String(init.body)) : undefined;
  if (method === "POST" && net.drop > 0) { net.drop -= 1; keep({ method, path: input, from: net.from, body, status: "dropped", answer: null }); throw new TypeError("request lost"); }
  const res = await fetch(CORE + input, { ...init, headers });
  const text = await res.clone().text();
  const lost = method === "POST" && net.lose > 0;
  keep({ method, path: input, from: net.from, body, status: res.status, answer: text ? JSON.parse(text) : null, ...(lost ? { lost } : {}) });
  if (lost) { net.lose -= 1; throw new TypeError("answer lost"); }
  return res;
}) as typeof fetch;
const http = new HttpSource("web", { fetch: wire, token: () => TOKEN });
const host: ViewHost = {
  open: (id) => http.openView(id), edit: (e) => http.editView(e), file: (ref) => http.deskFile(ref.repo, ref.path),
  access: { access: (f) => http.deskAccess(f), allow: (f, shown, agent, can) => http.allowAccess(f, shown, agent, can), revoke: (f, agent) => http.revokeAccess(f, agent) },
  agents: [{ id: "alpha", name: "alpha" }, { id: "beta", name: "beta" }],
};

/** A call by another device of the owner, straight to the core. */
async function other(method: string, p: string, body?: unknown, from: string | null = OWNER) {
  const headers: Record<string, string> = { "X-Lina-Token": TOKEN, "X-Lina-Client": "web", "Content-Type": "application/json" };
  if (from) headers["X-Forwarded-For"] = from;
  const res = await fetch(CORE + "/api/lina" + p, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  return { status: res.status, body: await res.json() as Record<string, any> };
}
const source = async (view: string, name: string) => (await other("GET", `/desk/view?id=${view}`)).body.sources[name];

// The forge, changed beside the core as a person or a sync would change it.
const bare = () => path.join(DIR, "forge", "inbox.git");
const git = (cwd: string, ...args: string[]) => execFileSync("git", ["-c", "user.name=Someone", "-c", "user.email=someone", ...args], { cwd, encoding: "utf8" }).trim();
const commits = () => Number(git(bare(), "rev-list", "--count", "HEAD"));
const bytes = (p: string): string | null => { try { return git(bare(), "show", `HEAD:${p}`); } catch { return null; } };
function outside(message: string, change: (dir: string) => void) {
  const tmp = fs.mkdtempSync(path.join(DIR, "outside-")), branch = git(bare(), "symbolic-ref", "--short", "HEAD");
  git(DIR, "clone", "--quiet", bare(), tmp);
  change(tmp);
  git(tmp, "add", "--all");
  git(tmp, "commit", "--quiet", "--message", message);
  git(tmp, "push", "--quiet", "origin", `HEAD:refs/heads/${branch}`);
  fs.rmSync(tmp, { recursive: true, force: true });
}
/** The file removed in one commit and written again at the same path in the next, with these bytes. */
function remake(p: string, content: string) {
  outside(`Remove ${p}`, (d) => fs.rmSync(path.join(d, p)));
  outside(`Write ${p} again`, (d) => { fs.mkdirSync(path.dirname(path.join(d, p)), { recursive: true }); fs.writeFileSync(path.join(d, p), `${content}\n`); });
}

const part = (id: string) => screen.getAllByTestId("view-part").find((el) => el.dataset.part === id)!;
const states = () => screen.getAllByTestId("view-part").map((el) => `${el.dataset.part}:${el.dataset.state}`);
const chips = (id: string) => within(part(id)).getAllByRole("button").map((b) => `${b.textContent}${b.getAttribute("aria-pressed") === "true" ? "*" : ""}${b.dataset.pending ? "~" : ""}`);
const alert = (id: string) => within(part(id)).queryByRole("alert")?.textContent ?? null;
const field = () => within(part("new_item")).getByLabelText("What to review") as HTMLInputElement;
const add = () => fireEvent.click(within(part("new_item")).getByRole("button", { name: VIEW_WORD.add }));
const posts = () => calls.filter((c) => c.method === "POST");
async function show(id: string) {
  await act(async () => cleanup());
  render(<ViewScreen id={id} io={host} />);
  await screen.findByRole("heading");
}
function begin(name: string) { current = name; calls.length = 0; net.from = OWNER; net.drop = 0; net.lose = 0; }

// A real core writes through Git: an answer takes seconds, and much longer on a loaded machine.
configure({ asyncUtilTimeout: 60_000 });
afterEach(async () => { await act(async () => cleanup()); });

describe.skipIf(!CORE || !DIR)("views on a real #26 core", () => {
  test("1 the Desk's list and both seeded views open with their sources", async () => {
    begin("1-list-open");
    const list = await http.views();
    expect(list.ok && list.views.map((v) => v.id).sort()).toEqual([COMPARE, QUEUE].sort());
    const queue = await http.openView(QUEUE), compare = await http.openView(COMPARE);
    expect(queue.ok && queue.view.sources.items).toMatchObject({ state: "ok", records: [] });
    expect(queue.ok && queue.view.can.sources.items).toEqual(expect.arrayContaining(["read", "add"]));
    expect(compare.ok && compare.view.sources.mixes.files?.every((f) => typeof f.version === "string")).toBe(true);
    expect(compare.ok && compare.view.sources.pick).toMatchObject({ state: "ok", records: [{ id: "one" }] });
    expect(await http.openView("view_000000000000")).toEqual({ ok: false, code: "unknown_view" });
  });

  test("2 an add shows once saved, and a fresh read and the file hold it", async () => {
    begin("2-edit-reread");
    const before = commits();
    await show(QUEUE);
    fireEvent.input(field(), { target: { value: "Invoice" } });
    add();
    await waitFor(() => expect(within(part("queue")).getByText("Invoice")).toBeTruthy());
    expect(field().value).toBe("");
    const read = await source(QUEUE, "items");
    expect(read.records.map((r: { title: string }) => r.title)).toEqual(["Invoice"]);
    expect(read.version).toBe((posts()[0].answer as { version: string }).version);
    expect(JSON.parse(bytes(ITEMS)!).map((r: { title: string }) => r.title)).toEqual(["Invoice"]);
    expect(commits()).toBe(before + 1);
  });

  test("3 typed input is there when the view opens again, and nothing was sent", async () => {
    begin("3-typed-kept");
    await show(QUEUE);
    fireEvent.input(field(), { target: { value: "Not sent yet" } });
    await show(QUEUE);
    expect(field().value).toBe("Not sent yet");
    expect(posts()).toHaveLength(0);
    fireEvent.input(field(), { target: { value: "" } });
  });

  test("4 another device saved first: a conflict keeps the typed text and shows the latest; sent again it goes over it", async () => {
    begin("4-conflict");
    await show(QUEUE);
    const now = await source(QUEUE, "items");
    const theirs = await other("POST", "/desk/view/edit", { id: QUEUE, source: "items", base: now.version, request_id: crypto.randomUUID(), change: { add: { values: { title: "From the laptop" } } } });
    expect(theirs.status).toBe(200);
    const stored = bytes(ITEMS);
    fireEvent.input(field(), { target: { value: "From the phone" } });
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.conflict));
    expect(posts()[0].status).toBe(409);
    expect(field().value).toBe("From the phone");
    expect(within(part("queue")).getByText("From the laptop")).toBeTruthy();
    expect(bytes(ITEMS)).toBe(stored);
    add();
    await waitFor(() => expect(within(part("queue")).getByText("From the phone")).toBeTruthy());
    expect(posts()[1].status).toBe(200);
    expect((posts()[1].body as { request_id: string }).request_id).not.toBe((posts()[0].body as { request_id: string }).request_id);
    expect(JSON.parse(bytes(ITEMS)!).map((r: { title: string }) => r.title)).toEqual(["Invoice", "From the laptop", "From the phone"]);
  });

  test("5 a save whose answer was lost is sent again as it was and written once", async () => {
    begin("5-lost-answer");
    await show(QUEUE);
    const before = commits();
    net.lose = 1;
    fireEvent.input(field(), { target: { value: "Receipt" } });
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.saveFailed));
    expect(field().value).toBe("Receipt");
    add();
    await waitFor(() => expect(within(part("queue")).getByText("Receipt")).toBeTruthy());
    const [first, again] = posts();
    expect([first.status, first.lost, again.status]).toEqual([200, true, 200]);
    expect(again.body).toEqual(first.body);
    expect(JSON.parse(bytes(ITEMS)!).filter((r: { title: string }) => r.title === "Receipt")).toHaveLength(1);
    expect(commits()).toBe(before + 1);
  });

  test("6 a save lost on the way, then the file made again with the same bytes: sent again it is a conflict, never written", async () => {
    begin("6-remade-same-bytes");
    await show(QUEUE);
    net.drop = 1;
    fireEvent.input(field(), { target: { value: "Old screen" } });
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.saveFailed));
    const old = await source(QUEUE, "items"), content = bytes(ITEMS)!;
    remake(ITEMS, content);
    const remade = await source(QUEUE, "items");
    expect(bytes(ITEMS)).toBe(content);
    expect(remade.version).not.toBe(old.version);
    const before = commits();
    await show(QUEUE);
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.conflict));
    const sent = posts().filter((c) => c.status !== "dropped");
    expect(sent[0].body).toEqual(posts()[0].body);
    expect(sent[0].status).toBe(409);
    expect([bytes(ITEMS), commits()]).toEqual([content, before]);
    expect(field().value).toBe("Old screen");
    // Only a new tap, over the file shown now, writes.
    add();
    await waitFor(() => expect(within(part("queue")).getByText("Old screen")).toBeTruthy());
    expect((posts().at(-1)!.body as { base: string }).base).toBe(remade.version);
  });

  test("7 a save written with its answer lost, then the file made again as before it: sent again it is a conflict", async () => {
    begin("7-written-then-remade");
    await show(QUEUE);
    const content = bytes(ITEMS)!;
    net.lose = 1;
    fireEvent.input(field(), { target: { value: "Ghost" } });
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.saveFailed));
    expect(bytes(ITEMS)).toContain("Ghost");
    remake(ITEMS, content);
    const before = commits();
    await show(QUEUE);
    add();
    await waitFor(() => expect(alert("new_item")).toBe(VIEW_WORD.conflict));
    expect(posts()[1].body).toEqual(posts()[0].body);
    expect(posts()[1].status).toBe(409);
    expect([bytes(ITEMS), commits()]).toEqual([content, before]);
    expect(field().value).toBe("Ghost");
    fireEvent.input(field(), { target: { value: "" } });
  });

  test("8 a pick is one set on the one record; a lost move then another device's move never overwrites the later one", async () => {
    begin("8-pick");
    await show(COMPARE);
    expect(chips("pick")).toEqual(["1", "2", "3"]);
    fireEvent.click(within(part("pick")).getByRole("button", { name: "1" }));
    await waitFor(() => expect(chips("pick")).toEqual(["1*", "2", "3"]));
    expect(posts()[0].body).toMatchObject({ source: "pick", change: { set: { record: "one", values: { chosen: "f_a1" } } } });
    expect(JSON.parse(bytes(PICK)!)).toEqual([{ id: "one", chosen: "f_a1" }]);
    net.lose = 1;
    fireEvent.click(within(part("pick")).getByRole("button", { name: "2" }));
    await waitFor(() => expect(alert("pick")).toBe(VIEW_WORD.saveFailed));
    const now = await source(COMPARE, "pick");
    expect(now.records).toEqual([{ id: "one", chosen: "f_b2" }]);
    expect((await other("POST", "/desk/view/edit", { id: COMPARE, source: "pick", base: now.version, request_id: crypto.randomUUID(), change: { set: { record: "one", values: { chosen: "f_c3" } } } })).status).toBe(200);
    await show(COMPARE);
    fireEvent.click(within(part("pick")).getByRole("button", { name: "2" }));
    await waitFor(() => expect(posts()).toHaveLength(3));
    // The move sent again is the lost one as it was; the core keeps the later move and the screen shows it.
    expect(posts()[2].body).toEqual(posts()[1].body);
    await waitFor(() => expect(chips("pick").find((c) => c.includes("*"))).toMatch(/^3\*/));
    expect(JSON.parse(bytes(PICK)!)).toEqual([{ id: "one", chosen: "f_c3" }]);
    console.log("CASE 8 resend", posts()[2].status, JSON.stringify(posts()[2].answer), "| chips", chips("pick").join(" "), "| notice", alert("pick"));
  });

  test("9 only an owner device writes: another device opens the view to read, offered no button, and a write from it is refused", async () => {
    begin("9-owner-device");
    const stored = bytes(ITEMS);
    net.from = STRANGER;
    await show(QUEUE);
    expect(states()).toEqual(["new_item:read-only", "by_state:ready", "queue:ready"]);
    expect(within(part("new_item")).queryByRole("button", { name: VIEW_WORD.add })).toBeNull();
    const opened = calls.find((c) => c.method === "GET" && c.path.includes(QUEUE))!;
    expect((opened.answer as { can: { sources: Record<string, string[]> } }).can.sources.items).toEqual(["read"]);
    // The core refuses it too, whatever a screen offers.
    const now = await source(QUEUE, "items");
    const tried = await other("POST", "/desk/view/edit", { id: QUEUE, source: "items", base: now.version, request_id: crypto.randomUUID(), change: { add: { values: { title: "From a stranger" } } } }, STRANGER);
    expect([tried.status, tried.body.error.code]).toEqual([403, "not_owner_device"]);
    const bare = await other("POST", "/desk/view/edit", { id: QUEUE, source: "items", base: now.version, request_id: crypto.randomUUID(), change: { add: { values: { title: "From nowhere" } } } }, null);
    expect([bare.status, bare.body.error.code]).toEqual([403, "not_owner_device"]);
    expect(bytes(ITEMS)).toBe(stored);
    net.from = OWNER;
    await show(QUEUE);
    expect(states()).toEqual(["new_item:ready", "by_state:ready", "queue:ready"]);
    expect(within(part("new_item")).getByRole("button", { name: VIEW_WORD.add })).toBeTruthy();
  });

  test("10 a mix that is gone keeps its place and cannot be opened or picked", async () => {
    begin("10-file-gone");
    outside("Remove a mix", (d) => fs.rmSync(path.join(d, GOAL, "mix-c.wav")));
    const mixes = await source(COMPARE, "mixes");
    expect(mixes.files.map((f: { id: string; version: string | null }) => [f.id, f.version === null])).toEqual([["f_a1", false], ["f_b2", false], ["f_c3", true]]);
    await show(COMPARE);
    expect(within(part("pick")).getByRole("button", { name: "3" }).hasAttribute("disabled")).toBe(true);
    expect(within(part("listen")).getByRole("tab", { name: "3" }).hasAttribute("disabled")).toBe(true);
  });

  test("11 a source whose file is gone takes no write; the screen says so and keeps the typed text", async () => {
    begin("11-source-missing");
    await show(QUEUE);
    const kept = bytes(ITEMS)!;
    outside("Remove the queue's data", (d) => fs.rmSync(path.join(d, ITEMS)));
    try {
      fireEvent.input(field(), { target: { value: "Nowhere" } });
      add();
      await waitFor(() => expect(posts()[0]?.status).toBe(409));
      expect((posts()[0].answer as { error: { code: string } }).error.code).toBe("source_missing");
      await waitFor(() => expect(states()).toContain("new_item:missing"));
      expect(bytes(ITEMS)).toBeNull();
    } finally {
      // The cases after this one use the queue: its data goes back, as a file of its own at the same path.
      outside("Put the queue's data back", (d) => { fs.mkdirSync(path.dirname(path.join(d, ITEMS)), { recursive: true }); fs.writeFileSync(path.join(d, ITEMS), `${kept}\n`); });
    }
  });

  test("12 the owner lets beta edit chosen files and takes it back, for the files shown; nothing else changes", async () => {
    begin("12-access");
    const NOTES = `${GOAL}/view_3f9a1c20b7de/data/notes.json`, MIX = `${GOAL}/mix-a.wav`;
    const io = host.access!, f = (p: string) => ({ repo: "inbox", path: p });
    const shown = async (...paths: string[]) => Promise.all(paths.map(async (p) => { const r = await io.access(f(p)); if (!r.ok) throw new Error(`unread ${p}`); return { at: f(p), file: r.file }; }));
    const can = async (p: string, agent = "beta") => (await other("GET", `/desk/access?${new URLSearchParams({ repo: "inbox", path: p })}`)).body.agents.find((a: { agent: string; by: string }) => a.agent === agent && a.by !== "goal")?.can ?? null;
    const kinds = (r: Awaited<ReturnType<typeof applyAccess>>) => r.map((x) => (x.outcome.kind === "refused" ? `refused:${x.outcome.code}` : x.outcome.kind));
    // beta reads one mix already, from before; it is never chosen below and stays.
    const mix = (await shown(MIX))[0];
    expect((await other("POST", "/desk/access/allow", { repo: "inbox", path: MIX, file: mix.file, agent: "beta", can: "read" })).status).toBe(200);
    // Two files at once, the second answer lost after the core wrote it.
    net.lose = 0;
    const first = await applyAccess(io, await shown(PICK, NOTES), { agent: "beta", can: "edit" });
    expect(kinds(first)).toEqual(["applied", "applied"]);
    expect([await can(PICK), await can(NOTES), await can(MIX)]).toEqual(["edit", "edit", "read"]);
    net.lose = 1;
    const lost = await applyAccess(io, await shown(PICK), { agent: "beta", can: "read" });
    expect(kinds(lost)).toEqual(["applied"]);
    expect(posts().filter((c) => c.path.endsWith("/desk/access/allow")).at(-1)!.lost).toBe(true);
    // The notes made again at their path, same bytes, after the screen read them: nothing is allowed on the new file.
    const before = await shown(PICK, NOTES), notes = bytes(NOTES)!;
    remake(NOTES, notes);
    const replaced = await applyAccess(io, before, { agent: "beta", can: "edit" });
    expect(kinds(replaced)).toEqual(["applied", "replaced"]);
    expect([await can(PICK), await can(NOTES)]).toEqual(["edit", null]);
    // The core itself refuses an allowance for a file it no longer holds at the path.
    const stale = await other("POST", "/desk/access/allow", { repo: "inbox", path: NOTES, file: before[1].file, agent: "beta", can: "edit" });
    expect([stale.status, stale.body.error.code, typeof stale.body.file]).toEqual([409, "file_replaced", "string"]);
    // Taken back, the chosen file alone.
    const back = await applyAccess(io, await shown(PICK, NOTES), { agent: "beta", can: null });
    expect(kinds(back)).toEqual(["applied", "already"]);
    expect([await can(PICK), await can(MIX)]).toEqual([null, "read"]);
    // Another device may not change access.
    net.from = STRANGER;
    const refused = await applyAccess(io, await shown(PICK), { agent: "beta", can: "edit" });
    expect(kinds(refused)).toEqual(["refused:not_owner_device"]);
    net.from = OWNER;
    expect(await can(PICK)).toBeNull();
  });

  // be00e20f: what the core now refuses that a person can make from the app: a file of the view written through the
  // Desk's own file route (an owner device), by hand. The view's screen never writes a definition.
  async function deskPut(p: string, body: string) {
    const headers = { "X-Lina-Token": TOKEN, "X-Lina-Client": "web", "X-Forwarded-For": OWNER };
    const read = await fetch(`${CORE}/api/lina/desk/file?${new URLSearchParams({ repo: "inbox", path: p })}`, { headers });
    const tag = read.headers.get("ETag") ?? "";
    const put = await fetch(`${CORE}/api/lina/desk/file?${new URLSearchParams({ repo: "inbox", path: p })}`, { method: "PUT", headers: { ...headers, "If-Match": tag, "Content-Type": "application/octet-stream" }, body });
    return put.status;
  }

  /** The view drawn again, whether it opens or the screen says it cannot. */
  async function reopen(id: string): Promise<"open" | "gone"> {
    await act(async () => cleanup());
    render(<ViewScreen id={id} io={host} />);
    await waitFor(() => expect(screen.queryByTestId("view-gone") ?? screen.queryByRole("heading")).not.toBeNull());
    return screen.queryByTestId("view-gone") ? "gone" : "open";
  }

  test("13 records that share an id, saved by hand through the Desk while the view is open: the save is refused and not shown as saved, nothing is written, the view no longer opens; fixed, it takes edits again", async () => {
    begin("13-shared-record-id");
    const good = bytes(ITEMS)!;
    try {
      await show(QUEUE);
      expect(await deskPut(ITEMS, `${JSON.stringify([{ id: "r_same", title: "One" }, { id: "r_same", title: "Two" }], null, 2)}\n`)).toBe(200);
      const stored = bytes(ITEMS);
      fireEvent.input(field(), { target: { value: "Third" } });
      add();
      await waitFor(() => expect(alert("new_item")).not.toBeNull());
      const answer = posts()[0].answer as { error?: { code: string } };
      console.log("CASE 13 edit", posts()[0].status, answer.error?.code, "| notice", alert("new_item"));
      expect([posts()[0].status, answer.error?.code]).toEqual([400, "invalid_edit"]);
      expect(alert("new_item")).toBe(VIEW_WORD.cannotSave);
      expect(field().value).toBe("Third");
      expect(within(part("queue")).queryByText("Third")).toBeNull();
      expect(bytes(ITEMS)).toBe(stored);
      const opened = await other("GET", `/desk/view?id=${QUEUE}`);
      console.log("CASE 13 open", opened.status, opened.body.error?.code);
      expect(await reopen(QUEUE)).toBe("gone");
      expect(screen.getByTestId("view-gone").textContent).toBe(VIEW_WORD.gone);
    } finally {
      expect(await deskPut(ITEMS, good)).toBe(200);
    }
    expect(await reopen(QUEUE)).toBe("open");
    fireEvent.input(field(), { target: { value: "After the fix" } });
    add();
    await waitFor(() => expect(within(part("queue")).getByText("After the fix")).toBeTruthy());
  });

  test("14 a definition of the wrong shape or with a source name that is no plain name, saved by hand while the view is open: no edit is taken or shown as saved, the view no longer opens, the other view still does", async () => {
    begin("14-bad-definition");
    const DEF = "views/view_7c2e91a04b6d/view.json", good = bytes(DEF)!;
    const renamed = JSON.parse(good);
    renamed.sources = { "../items": renamed.sources.items };
    try {
      for (const [what, doc] of [["actions as a list", { ...JSON.parse(good), actions: ["add"] }], ["a source named ../items", renamed]] as const) {
        calls.length = 0;
        expect(await reopen(QUEUE)).toBe("open");
        const items = bytes(ITEMS);
        expect(await deskPut(DEF, `${JSON.stringify(doc, null, 2)}\n`)).toBe(200);
        fireEvent.input(field(), { target: { value: `Through ${what}` } });
        add();
        await waitFor(() => expect(alert("new_item")).not.toBeNull());
        const answer = posts()[0].answer as { error?: { code: string } };
        const listed = await other("GET", "/desk/views"), opened = await other("GET", `/desk/view?id=${QUEUE}`);
        console.log(`CASE 14 ${what}: edit ${posts()[0].status} ${answer.error?.code} | notice ${alert("new_item")} | list ${JSON.stringify(listed.body.views?.map((v: { id: string }) => v.id))} | open ${opened.status} ${opened.body.error?.code}`);
        expect(posts()[0].status).not.toBe(200);
        expect(alert("new_item")).not.toBe(null);
        expect(field().value).toBe(`Through ${what}`);
        expect(bytes(ITEMS)).toBe(items);
        expect(await reopen(QUEUE)).toBe("gone");
        expect(listed.body.views?.map((v: { id: string }) => v.id)).toContain(COMPARE);
        expect((await other("GET", `/desk/view?id=${COMPARE}`)).status).toBe(200);
        expect(await deskPut(DEF, good)).toBe(200);
      }
    } finally {
      if (bytes(DEF) !== good) await deskPut(DEF, good);
    }
    expect(await reopen(QUEUE)).toBe("open");
  });
});
