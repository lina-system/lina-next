// lina#25 in the built app on a real #26 core (LINA25_CORE, proxied by the preview through LINA_CORE_URL), as the
// owner's device: the Desk's list, a view's edit read again after a reload, typed text kept across navigation, a pick,
// and a conflict with another device. Captures go to captures/live-*.png.
import { mkdirSync } from "node:fs";
import { expect as baseExpect, test, type Page, type TestInfo } from "@playwright/test";
import { settledAnimations } from "./helpers";

// A real core writes through Git: on a loaded machine each step may take many seconds.
const expect = baseExpect.configure({ timeout: 60_000 });

const CORE = process.env.LINA25_CORE ?? "", OWNER = "100.64.0.1", TOKEN = "synthetic-app-token";
const QUEUE = "view_7c2e91a04b6d", COMPARE = "view_3f9a1c20b7de";
const port = Number(process.env.LINA_PREVIEW_PORT ?? 4173);
const phone = (info: TestInfo) => info.project.name.startsWith("phone");
const tag = (info: TestInfo) => `${phone(info) ? "390" : "1280"}${info.project.name.includes("dark") ? "-dark" : ""}${info.project.name.includes("webkit") ? "-webkit" : ""}`;
const part = (page: Page, id: string) => page.locator(`[data-part="${id}"]`);
const shot = async (page: Page, name: string, info: TestInfo) => { await settledAnimations(page); await page.screenshot({ path: `captures/live-${name}-${tag(info)}.png`, fullPage: true, animations: "disabled" }); };

test.skip(!CORE, "needs a real core: LINA25_CORE");
test.use({
  storageState: { cookies: [], origins: [{ origin: `http://127.0.0.1:${port}`, localStorage: [{ name: "lina-app:token", value: TOKEN }] }] },
  extraHTTPHeaders: { "X-Forwarded-For": OWNER },
});
test.beforeAll(() => { mkdirSync("captures", { recursive: true }); });
// A real core writes through Git; on a loaded machine one step can take many seconds.
test.beforeEach(() => { test.setTimeout(180_000); });

async function other(path: string, body?: unknown) {
  const headers: Record<string, string> = { "X-Lina-Token": TOKEN, "X-Lina-Client": "web", "X-Forwarded-For": OWNER, "Content-Type": "application/json" };
  const res = await fetch(`${CORE}/api/lina${path}`, { method: body ? "POST" : "GET", headers, body: body ? JSON.stringify(body) : undefined });
  return { status: res.status, body: await res.json() as Record<string, any> };
}

test("from the Desk, an add is read again after a reload, typed text survives leaving, and another device's save is a conflict", async ({ page }, info) => {
  const mine = `Invoice ${info.project.name}`, half = `Half typed ${info.project.name}`;
  await page.goto("/app/#/desk");
  const list = page.getByTestId("desk-views");
  await expect(list.getByTestId("view-row")).toHaveCount(2, { timeout: 60_000 });
  expect((await list.getByTestId("view-row").allTextContents()).sort()).toEqual(["Mix comparison", "Review queue"]);
  await shot(page, "desk", info);
  await list.getByText("Review queue").click();
  await expect(page.getByRole("heading", { name: "Review queue" })).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`#/views/${QUEUE}$`));

  const form = part(page, "new_item");
  await form.getByLabel("What to review").fill(mine);
  await form.getByRole("button", { name: "추가" }).click();
  await expect(part(page, "queue")).toContainText(mine, { timeout: 60_000 });
  await page.reload();
  await expect(part(page, "queue")).toContainText(mine, { timeout: 60_000 });
  const read = await other(`/desk/view?id=${QUEUE}`);
  expect(read.body.sources.items.records.map((r: { title: string }) => r.title)).toContain(mine);

  await form.getByLabel("What to review").fill(half);
  await page.goto("/app/#/desk");
  await page.getByTestId("desk-views").getByText("Review queue").click();
  await expect(part(page, "new_item").getByLabel("What to review")).toHaveValue(half);

  // Another device saves first, over the same version.
  const now = await other(`/desk/view?id=${QUEUE}`);
  expect((await other("/desk/view/edit", { id: QUEUE, source: "items", base: now.body.sources.items.version, request_id: crypto.randomUUID(), change: { add: { values: { title: `Laptop ${info.project.name}` } } } })).status).toBe(200);
  await form.getByRole("button", { name: "추가" }).click();
  await expect(form.getByRole("alert")).toHaveText("저장 충돌", { timeout: 60_000 });
  await expect(form.getByLabel("What to review")).toHaveValue(half);
  await expect(part(page, "queue")).toContainText(`Laptop ${info.project.name}`);
  await shot(page, "queue-conflict", info);
  await form.getByRole("button", { name: "추가" }).click();
  await expect(part(page, "queue")).toContainText(half, { timeout: 60_000 });
  await expect(form.getByRole("alert")).toHaveCount(0);
});

test("a pick on the comparison saves through the core and is there after a reload", async ({ page }, info) => {
  await page.goto(`/app/#/views/${COMPARE}`);
  await expect(page.getByRole("heading", { name: "Mix comparison" })).toBeVisible({ timeout: 60_000 });
  const chips = part(page, "pick").getByRole("button");
  await expect(chips).toHaveText(["1", "2", "3"]);
  const free = (await chips.evaluateAll((els) => els.map((e) => e.getAttribute("aria-pressed")))).findIndex((p) => p !== "true");
  const name = String(free + 1);
  await part(page, "pick").getByRole("button", { name }).click();
  await expect(part(page, "pick").getByRole("button", { name })).toHaveAttribute("aria-pressed", "true", { timeout: 60_000 });
  await page.reload();
  await expect(part(page, "pick").getByRole("button", { name })).toHaveAttribute("aria-pressed", "true", { timeout: 60_000 });
  const read = await other(`/desk/view?id=${COMPARE}`);
  expect(read.body.sources.pick.records).toEqual([{ id: "one", chosen: ["f_a1", "f_b2", "f_c3"][free] }]);
  // The mix itself, read through the core's Desk file route.
  const file = page.waitForResponse((r) => r.url().includes("/api/lina/desk/file") && r.request().method() === "GET", { timeout: 60_000 });
  await part(page, "listen").getByRole("tab", { name }).click();
  expect((await file).status()).toBe(200);
  await expect(part(page, "listen").locator("audio")).toHaveCount(1, { timeout: 60_000 });
  await expect(page.locator("body")).not.toContainText("mix-");
  await shot(page, "compare", info);
});

test.describe("from a device that is not the owner's", () => {
  test.use({ extraHTTPHeaders: { "X-Forwarded-For": "100.64.0.2" } });
  test("the view reads, offers no add button, and the core keeps its records", async ({ page }, info) => {
    const before = (await other(`/desk/view?id=${QUEUE}`)).body.sources.items.records.length;
    await page.goto(`/app/#/views/${QUEUE}`);
    await expect(page.getByRole("heading", { name: "Review queue" })).toBeVisible({ timeout: 60_000 });
    await expect(part(page, "new_item")).toHaveAttribute("data-state", "read-only");
    await expect(part(page, "new_item").getByRole("button", { name: "추가" })).toHaveCount(0);
    await shot(page, "queue-other-device", info);
    expect((await other(`/desk/view?id=${QUEUE}`)).body.sources.items.records.length).toBe(before);
  });
});
