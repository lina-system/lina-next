// lina#25 inside the app: the Desk lists views by name and opens them by id, a goal lists its own views among its
// results, the original files open as they are, and the same view opens again with what was typed, on a phone too.
import { act, cleanup, fireEvent, waitFor, within } from "@testing-library/preact";
import { afterEach, expect, test } from "vitest";
import { SyntheticSource } from "../data/synthetic-source";
import { VIEW_EXAMPLES } from "../data/synthetic-views";
import { href, parse } from "../router";
import { openApp } from "../test/helpers";
import { VIEW_WORD } from "../words";

afterEach(async () => { await act(async () => cleanup()); });
const now = () => Math.floor(Date.now() / 1000);

test("a view has one address by its id, under the Desk", () => {
  expect(parse("#/views/view_3f9a1c20b7de")).toEqual({ name: "view", id: "view_3f9a1c20b7de" });
  expect(href({ name: "view", id: "view_3f9a1c20b7de" })).toBe("#/views/view_3f9a1c20b7de");
  expect(parse("#/views/view_3f9a1c20b7de", true)).toEqual({ name: "todos" });
});

test("the Desk lists views by name and opens one by its id; typed input is there when it opens again", async () => {
  const app = await openApp("#/desk");
  const list = await waitFor(() => app.getByTestId("desk-views"));
  expect(within(list).getAllByTestId("view-row").map((a) => a.textContent)).toEqual(["Review queue", "Mix comparison"]);
  expect(within(list).getAllByTestId("view-row").map((a) => a.getAttribute("href"))).toEqual(["#/views/view_7c2e91a04b6d", "#/views/view_3f9a1c20b7de"]);
  fireEvent.click(within(list).getByText("Review queue"));
  const field = await waitFor(() => app.getByLabelText("What to review"));
  fireEvent.input(field, { target: { value: "Lease" } });
  fireEvent.click(within(app.getByTestId("desk-views")).getByText("Mix comparison"));
  await waitFor(() => expect(app.getByRole("heading", { name: "Mix comparison" })).toBeTruthy());
  fireEvent.click(within(app.getByTestId("desk-views")).getByText("Review queue"));
  expect(((await waitFor(() => app.getByLabelText("What to review"))) as HTMLInputElement).value).toBe("Lease");
});

test("a view's original files open as they are, unless the view hides their names", async () => {
  const source = new SyntheticSource({ now: now() });
  const open = { ...VIEW_EXAMPLES.compare, id: "view_000000000001", title: "Open names", layout: VIEW_EXAMPLES.compare.layout.map((p) => (p.id === "listen" ? { ...p, labels: "shown" as const } : p)) };
  source.viewCore.put(open);
  const app = await openApp("#/views/view_000000000001", { source });
  const originals = await waitFor(() => app.getByTestId("view-originals"));
  expect(within(originals).getAllByRole("link").map((a) => [a.textContent, a.getAttribute("href")])).toEqual([
    ["mix-a.wav", "#/desk/album/0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70/mix-a.wav"], ["mix-b.wav", "#/desk/album/0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70/mix-b.wav"], ["mix-c.wav", "#/desk/album/0f3b6c1e-5a7d-4c2b-9e10-2b7c4d5e6f70/mix-c.wav"],
  ]);
  cleanup();
  const hidden = await openApp("#/views/view_3f9a1c20b7de");
  await waitFor(() => hidden.getByRole("heading", { name: "Mix comparison" }));
  expect(hidden.queryByTestId("view-originals")).toBeNull();
});

test("a goal lists its own views among its results and opens them by id", async () => {
  const source = new SyntheticSource({ now: now() });
  source.viewCore.put({ ...VIEW_EXAMPLES.queue, id: "view_00000000000a", title: "G2 checks", goal: "G2" });
  const app = await openApp("#/goals/G2", { source });
  const box = await waitFor(() => app.getByTestId("goal-views"));
  expect(within(box).getAllByTestId("view-row").map((a) => [a.textContent, a.getAttribute("href")])).toEqual([["G2 checks", "#/views/view_00000000000a"]]);
  cleanup();
  const other = await openApp("#/goals/G4", { source });
  await waitFor(() => other.getByTestId("screen-goal"));
  expect(other.queryByTestId("goal-views")).toBeNull();
});

test("on a phone the view opens from the Desk and a pick saves through the core", async () => {
  const source = new SyntheticSource({ now: now() });
  const app = await openApp("#/desk", { source, wide: false });
  fireEvent.click(await waitFor(() => within(app.getByTestId("desk-views")).getByText("Mix comparison")));
  const pick = await waitFor(() => { const el = app.container.querySelector<HTMLElement>('[data-part="pick"]'); expect(el).not.toBeNull(); return el!; });
  fireEvent.click(within(pick).getByRole("button", { name: "1" }));
  await waitFor(() => expect(within(pick).getByRole("button", { name: "1" }).getAttribute("aria-pressed")).toBe("true"));
  expect(source.viewCore.edits.map((e) => e.change)).toEqual([{ set: { record: "one", values: { chosen: "f_a1" } } }]);
  expect(app.queryByText(VIEW_WORD.conflict)).toBeNull();
});

test("a card in the agent's chat opens the view by its id, titled as it was when written, and names no id", async () => {
  const source = new SyntheticSource({ now: now() });
  const history = source.agentTalkHistory.bind(source);
  source.agentTalkHistory = async (agent: string) => {
    const read = await history(agent);
    if (read.kind !== "data" || agent !== "ag-1") return read;
    const at = Math.max(0, ...read.data.messages.map((m) => m.timestamp ?? 0)) + 1;
    return { ...read, data: { ...read.data, messages: [...read.data.messages, { id: "m-view", role: "assistant", content: "Pick the mix you like.", timestamp: at, ref: { kind: "view", id: "view_3f9a1c20b7de", title: "Mix comparison" } }] } };
  };
  const app = await openApp("#/talk/ag-1", { source });
  const card = await waitFor(() => app.getByTestId("view-card"));
  expect(within(card).getByTestId("view-card-title").textContent).toBe("Mix comparison");
  expect(card.textContent).toBe("Mix comparisonPick the mix you like.");
  expect(card.getAttribute("href")).toBe("#/views/view_3f9a1c20b7de");
  expect(app.container.querySelector("[data-testid=talk-group]")?.closest("ol")?.textContent).not.toContain("view_");
  fireEvent.click(card);
  await waitFor(() => expect(app.getByRole("heading", { name: "Mix comparison" })).toBeTruthy());
});
