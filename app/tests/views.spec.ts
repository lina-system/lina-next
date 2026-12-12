// lina#25 in the built app on the synthetic core: the two shared #26 examples at 1280 and 390, light and dark, in
// Chromium and WebKit, used by keyboard on the Mac and by touch on the phone. Captures go to captures/view-*.png.
import { mkdirSync } from "node:fs";
import { expect, test, type Page, type TestInfo } from "@playwright/test";
import { gotoSynthetic, settledAnimations } from "./helpers";

const QUEUE = "#/views/view_7c2e91a04b6d", COMPARE = "#/views/view_3f9a1c20b7de";
const phone = (info: TestInfo) => info.project.name.startsWith("phone");
const tag = (info: TestInfo, dark = false) => `${phone(info) ? "390" : "1280"}${dark || info.project.name.includes("dark") ? "-dark" : ""}${info.project.name.includes("webkit") ? "-webkit" : ""}`;
const part = (page: Page, id: string) => page.locator(`[data-part="${id}"]`);
const fits = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth + 1);

async function shot(page: Page, name: string, info: TestInfo, dark = false) {
  await settledAnimations(page);
  expect(await fits(page)).toBe(true);
  await page.screenshot({ path: `captures/view-${name}-${tag(info, dark)}.png`, fullPage: true, animations: "disabled" });
}

test.beforeAll(() => { mkdirSync("captures", { recursive: true }); });

test("the Desk lists views by name, and both views draw from the shared examples", async ({ page }, info) => {
  await gotoSynthetic(page, "#/desk");
  const list = page.getByTestId("desk-views");
  await expect(list.getByTestId("view-row")).toHaveText(["Review queue", "Mix comparison"]);
  await shot(page, "desk", info);
  await list.getByText("Mix comparison").click();
  await expect(page.getByRole("heading", { name: "Mix comparison" })).toBeVisible();
  await expect(part(page, "listen").getByRole("tab")).toHaveText(["1", "2", "3"]);
  await expect(part(page, "pick").getByRole("button", { name: "2" })).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator("body")).not.toContainText("mix-b");
  await shot(page, "compare", info);
  await gotoSynthetic(page, QUEUE);
  await expect(part(page, "queue")).toHaveAttribute("data-state", "empty");
  await shot(page, "queue", info);
  if (!info.project.name.includes("dark")) {
    await page.emulateMedia({ colorScheme: "dark" });
    await shot(page, "queue", info, true);
    await gotoSynthetic(page, COMPARE);
    await expect(part(page, "pick").getByRole("button", { name: "2" })).toHaveAttribute("aria-pressed", "true");
    await shot(page, "compare", info, true);
  }
});

test("by keyboard: add to the queue with Enter, move the pick with Enter, and write a memo", async ({ page }, info) => {
  test.skip(phone(info), "the phone is used by touch");
  await gotoSynthetic(page, QUEUE);
  const what = part(page, "new_item").getByLabel("What to review");
  await what.focus();
  await page.keyboard.type("Contract draft");
  await page.keyboard.press("Enter");
  await expect(part(page, "queue").getByRole("cell", { name: "Contract draft" })).toBeVisible();
  await expect(what).toHaveValue("");
  await gotoSynthetic(page, COMPARE);
  const one = part(page, "pick").getByRole("button", { name: "1" });
  await one.focus();
  await page.keyboard.press("Enter");
  await expect(one).toHaveAttribute("aria-pressed", "true");
  // WebKit moves focus to buttons with Option-Tab, as Safari does by default.
  await page.keyboard.press(info.project.name.includes("webkit") ? "Alt+Tab" : "Tab");
  await expect(part(page, "pick").getByRole("button", { name: "2" })).toBeFocused();
  await part(page, "memo").getByLabel("Comment").focus();
  await page.keyboard.type("too bright");
  await page.keyboard.press("Enter");
  await expect(part(page, "all_notes").getByRole("cell", { name: "too bright" })).toBeVisible();
  await shot(page, "compare-kept", info);
});

test("by touch on the phone: every control is a full touch target, and a tap moves the pick", async ({ page }, info) => {
  test.skip(!phone(info), "touch targets are a phone rule");
  await gotoSynthetic(page, COMPARE);
  const chips = part(page, "pick").getByRole("button");
  await expect(chips).toHaveCount(3);
  for (const box of await Promise.all((await chips.all()).map((c) => c.boundingBox()))) expect(box!.height).toBeGreaterThanOrEqual(44);
  await chips.nth(0).tap();
  await expect(chips.nth(0)).toHaveAttribute("aria-pressed", "true");
  await part(page, "listen").getByRole("tab", { name: "1" }).tap();
  const add = part(page, "memo").getByRole("button");
  expect((await add.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await shot(page, "compare-touch", info);
});
