// lina#25 on a real #26 core and the real engine, the model a mock answering by what it is asked (no paid call). The
// folder LINA25_SHARE_DIR holds `core-url` and the agents' tool answers by call id in `tool-results.json`; beta's turns
// follow the markers B1 and B2 in the messages below. The owner lets beta edit one source of a view from the view's
// "같이 쓰기" panel, beta works on that source alone in its own conversation and gets nothing else of the view, the
// owner takes it back, and beta's next edit from what it read before is refused and writes nothing.
import { mkdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { expect as baseExpect, test, type Page, type TestInfo } from "@playwright/test";
import { settledAnimations } from "./helpers";

// A real core writes through Git and a turn runs the real engine: on a loaded machine each step may take long.
const expect = baseExpect.configure({ timeout: 90_000 });
const DIR = process.env.LINA25_SHARE_DIR ?? "", TOKEN = "synthetic-app-token", OWNER = "100.64.0.1";
const COMPARE = "view_3f9a1c20b7de", NOTES = "0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70/view_3f9a1c20b7de/data/notes.json";
const PICK = "0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70/view_3f9a1c20b7de/data/pick.json";
const port = Number(process.env.LINA_PREVIEW_PORT ?? 4173);
const shot = async (page: Page, name: string, info: TestInfo) => { await settledAnimations(page); await page.screenshot({ path: `captures/share-${name}-${info.project.name === "phone" ? "390" : "1280"}.png`, fullPage: true, animations: "disabled" }); };
const core = () => readFileSync(path.join(DIR, "core-url"), "utf8").trim();
async function read(p: string) { return (await fetch(`${core()}/api/lina${p}`, { headers: { "X-Lina-Token": TOKEN, "X-Forwarded-For": OWNER } })).json() as Promise<Record<string, any>>; }
const access = async (p: string) => (await read(`/desk/access?${new URLSearchParams({ repo: "inbox", path: p })}`)).agents.filter((a: { agent: string; by: string }) => a.agent === "beta" && a.by !== "goal").map((a: { can: string }) => a.can);
const results = () => JSON.parse(readFileSync(path.join(DIR, "tool-results.json"), "utf8")) as Record<string, Record<string, any>>;
const notes = async () => ((await read(`/desk/view?id=${COMPARE}`)).sources.notes.records as { note: string }[]).map((r) => r.note);

test.skip(!DIR, "needs a core held for this run: LINA25_SHARE_DIR");
test.use({
  storageState: { cookies: [], origins: [{ origin: `http://127.0.0.1:${port}`, localStorage: [{ name: "lina-app:token", value: TOKEN }] }] },
  extraHTTPHeaders: { "X-Forwarded-For": OWNER },
});
test.beforeEach(() => { test.setTimeout(600_000); mkdirSync("captures", { recursive: true }); });

async function panel(page: Page) {
  await page.goto(`/app/#/views/${COMPARE}`);
  await expect(page.getByRole("heading", { name: "Mix comparison" })).toBeVisible();
  const box = page.getByTestId("view-sharing");
  await box.locator("summary").click();
  await box.getByRole("combobox").selectOption("beta");
  await expect(box.getByTestId("share-now").filter({ hasText: "확인 안 됨" })).toHaveCount(0);
  const row = (name: string) => box.getByTestId("share-file").filter({ has: page.locator(".title", { hasText: new RegExp(`^${name}$`) }) });
  return { box, row };
}

async function say(page: Page, words: string, done: string) {
  await page.goto("/app/#/talk/beta");
  const talk = page.getByTestId("agent-talk");
  await talk.getByRole("textbox", { name: "메시지" }).fill(words);
  await talk.getByRole("button", { name: "보내기" }).click();
  await expect(talk).toContainText(done);
  return talk;
}

test("the owner lets beta edit the notes alone, beta works on them alone, and after it is taken back beta writes nothing", async ({ page }, info) => {
  const tag = info.project.name, pickBefore = (await read(`/desk/view?id=${COMPARE}`)).sources.pick.records;

  // The owner allows beta to edit the notes, from the view's panel.
  const allow = await panel(page);
  await allow.row("notes.json").locator("input").check();
  await allow.box.getByRole("button", { name: "편집 허용" }).click();
  await expect(allow.box.getByTestId("share-summary")).toHaveText("모두 적용");
  await expect(allow.row("notes.json").getByTestId("share-now")).toHaveText("편집");
  await expect(allow.row("pick.json").getByTestId("share-now")).toHaveText("");
  expect([await access(NOTES), await access(PICK)]).toEqual([["edit"], []]);
  await shot(page, "allowed", info);

  // beta's own conversation: it opens the view and gets the notes alone, adds one, and is refused the rest.
  const talk = await say(page, `Please add a note on the first mix. B1:${tag}`, `Done B1:${tag}`);
  await shot(page, "beta-chat", info);
  const r = results(), opened = r[`b1_open_${tag}`];
  expect(Object.keys(opened.sources)).toEqual(["notes"]);
  expect(Object.keys(opened.part.sources)).toEqual(["notes"]);
  expect(opened.part.layout.map((c: { id: string }) => c.id)).toEqual(["all_notes"]);
  expect(Object.keys(opened).sort()).toEqual(["can", "id", "part", "sources", "title"]);
  const told = JSON.stringify(opened);
  for (const hidden of ["pick", "mix-", "view.json", "alpha", "\"owner\"", "\"definition\""]) expect(told, `beta was told ${hidden}`).not.toContain(hidden);
  // The contract: no name of a source beta was not allowed. A field of the notes says which source its items are of.
  expect.soft(told, "beta was told the name of the mixes source").not.toContain("mixes");
  // Nor where the view sits in the Desk: its goal's folder, its own folder, the path of a source file.
  for (const place of ["0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70", "view_3f9a1c20b7de/", "data/notes.json", "\"path\"", "\"repo\""]) expect.soft(told, `beta was told the place ${place}`).not.toContain(place);
  expect(r[`b1_edit_${tag}`].record.note).toBe(`beta ${tag}`);
  expect(r[`b1_pick_${tag}`].error).toBeTruthy();
  expect(r[`b1_revise_${tag}`].error).toBeTruthy();
  expect(await notes()).toContain(`beta ${tag}`);
  expect((await read(`/desk/view?id=${COMPARE}`)).sources.pick.records).toEqual(pickBefore);
  await expect(talk).not.toContainText("view_");
  // beta's steps say what it did, opening and changing, and nothing of the view: no title, no id.
  await expect(talk).toContainText("도구 열기");
  await expect(talk).not.toContainText("Mix comparison");

  // The owner's screen shows beta's note.
  await page.goto(`/app/#/views/${COMPARE}`);
  await expect(page.locator('[data-part="all_notes"]')).toContainText(`beta ${tag}`);

  // The owner takes it back.
  const back = await panel(page);
  await back.row("notes.json").locator("input").check();
  await back.box.getByRole("button", { name: "회수" }).click();
  await expect(back.box.getByTestId("share-summary")).toHaveText("모두 적용");
  await expect(back.row("notes.json").getByTestId("share-now")).toHaveText("");
  expect(await access(NOTES)).toEqual([]);
  await shot(page, "revoked", info);

  // beta again, from what it read before: the view is gone for it and nothing is written.
  const count = (await notes()).length;
  await say(page, `Try once more. B2:${tag}`, `Done B2:${tag}`);
  const after = results();
  expect(after[`b2_open_${tag}`].error).toMatch(/no view has this id/);
  expect(after[`b2_edit_${tag}`].error).toMatch(/no view has this id/);
  expect(JSON.stringify(after[`b2_edit_${tag}`])).not.toContain("beta ");
  expect((await notes()).length).toBe(count);
  await shot(page, "beta-after", info);
});
