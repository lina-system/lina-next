// lina#25 end to end on a real #26 core and the real engine, with the scripted mock model (no paid call): the person
// asks an agent for a tool, the agent's card opens it, an entry survives a restart of the core, and a message that
// names the view from the @ list brings the agent's copy of it. LINA25_AGENT_DIR is a folder kept by whatever runs
// that core: it holds `core-url`; the core is restarted on the same database and Desk when `restart` appears there
// (and writes `restarted`), and on `stop` it writes the model's requests to `requests.txt` and ends.
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { expect as baseExpect, test, type Page } from "@playwright/test";
import { settledAnimations } from "./helpers";

// A real core writes through Git: on a loaded machine each step may take many seconds.
const expect = baseExpect.configure({ timeout: 60_000 });

const DIR = process.env.LINA25_AGENT_DIR ?? "", TOKEN = "synthetic-app-token", OWNER = "100.64.0.1";
const port = Number(process.env.LINA_PREVIEW_PORT ?? 4173);
const shot = async (page: Page, name: string) => { await settledAnimations(page); await page.screenshot({ path: `captures/agent-${name}.png`, fullPage: true, animations: "disabled" }); };
const core = () => readFileSync(path.join(DIR, "core-url"), "utf8").trim();
async function read(p: string) {
  const res = await fetch(`${core()}/api/lina${p}`, { headers: { "X-Lina-Token": TOKEN, "X-Forwarded-For": OWNER } });
  return res.json() as Promise<Record<string, any>>;
}
async function until(file: string) { for (let i = 0; i < 240 && !existsSync(path.join(DIR, file)); i += 1) await new Promise((r) => setTimeout(r, 500)); expect(existsSync(path.join(DIR, file))).toBe(true); }

test.skip(!DIR, "needs a core held for this run: LINA25_AGENT_DIR");
test.use({
  storageState: { cookies: [], origins: [{ origin: `http://127.0.0.1:${port}`, localStorage: [{ name: "lina-app:token", value: TOKEN }] }] },
  extraHTTPHeaders: { "X-Forwarded-For": OWNER },
});
test.setTimeout(300_000);
test.beforeAll(() => { mkdirSync("captures", { recursive: true }); });

test("an agent's tool: asked for, opened from its card, kept across a restart, named in a message and copied", async ({ page }) => {
  await page.goto("/app/#/talk/alpha");
  const talk = page.getByTestId("agent-talk");
  await talk.getByRole("textbox", { name: "메시지" }).fill("Make me a reading list.");
  await talk.getByRole("button", { name: "보내기" }).click();
  const card = talk.getByTestId("view-card");
  await expect(card.getByTestId("view-card-title")).toHaveText("Reading list", { timeout: 60_000 });
  await expect(card).toContainText("Add the books you want to read.");
  await expect(talk).not.toContainText("view_");
  await shot(page, "chat-card-1280");
  const id = await card.getAttribute("data-view");
  expect(id).toMatch(/^view_[0-9a-f]{12}$/);

  await card.click();
  await expect(page).toHaveURL(new RegExp(`#/views/${id}$`));
  await expect(page.getByRole("heading", { name: "Reading list" })).toBeVisible({ timeout: 60_000 });
  const form = page.locator('[data-part="new_item"]');
  await form.getByLabel("Book").fill("Dune");
  await form.getByRole("button", { name: "추가" }).click();
  await expect(page.locator('[data-part="queue"]')).toContainText("Dune", { timeout: 60_000 });
  expect((await read(`/desk/view?id=${id}`)).sources.items.records.map((r: { title: string }) => r.title)).toEqual(["Dune"]);
  await shot(page, "view-1280");

  // The core stops and starts again on the same database and Desk.
  writeFileSync(path.join(DIR, "restart"), "1");
  await until("restarted");
  await page.reload();
  await expect(page.getByRole("heading", { name: "Reading list" })).toBeVisible({ timeout: 60_000 });
  await expect(page.locator('[data-part="queue"]')).toContainText("Dune", { timeout: 60_000 });
  await page.goto("/app/#/desk");
  await expect(page.getByTestId("desk-views")).toContainText("Reading list", { timeout: 60_000 });

  // The person names the view from the @ list; the agent answers with a copy of it.
  await page.goto("/app/#/talk/alpha");
  await expect(talk.getByTestId("view-card-title")).toHaveText("Reading list", { timeout: 60_000 });
  const field = talk.getByRole("textbox", { name: "메시지" });
  await field.fill("Start a fresh one @Read");
  await expect(talk.getByTestId("mention-option")).toHaveText(["Reading list"], { timeout: 60_000 });
  await talk.getByTestId("mention-option").click();
  await expect(talk.getByTestId("attach-chip")).toHaveText("Reading list");
  await talk.getByRole("button", { name: "보내기" }).click();
  await expect(talk.getByTestId("view-card")).toHaveCount(2, { timeout: 60_000 });
  await expect(talk.getByTestId("view-card").nth(1)).toContainText("A fresh copy to start over.");
  await expect(talk.getByTestId("talk-chip")).toHaveText("도구");
  // The cards, the message and the agent's step lines name no id; a step says what it did, with the agent's own words.
  await expect(talk).not.toContainText("view_");
  await expect(talk).toContainText("도구 만들기Reading list");
  await expect(talk).toContainText("도구 만들기A fresh copy to start over.");
  await shot(page, "chat-reused-1280");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(talk.getByTestId("view-card")).toHaveCount(2, { timeout: 60_000 });
  await shot(page, "chat-reused-390");
  const copy = talk.getByTestId("view-card").nth(1), copyId = await copy.getAttribute("data-view");
  expect(copyId).not.toBe(id);
  await copy.click();
  await expect(page.getByRole("heading", { name: "Reading list" })).toBeVisible({ timeout: 60_000 });
  await expect(page.locator('[data-part="queue"]')).toHaveAttribute("data-state", "empty");
  await shot(page, "copy-390");
  expect((await read(`/desk/view?id=${id}`)).sources.items.records).toHaveLength(1);

  writeFileSync(path.join(DIR, "stop"), "1");
  await until("requests.txt");
  expect(readFileSync(path.join(DIR, "requests.txt"), "utf8")).toContain(`@view:${id}`);
});
