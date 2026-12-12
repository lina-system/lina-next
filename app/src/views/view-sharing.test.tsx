// The owner's "같이 쓰기" panel of a view (#26 v0.7, proposed) on the synthetic access core: only the files the view's
// sources name, never its definition; each row shows what the core holds after the calls.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/preact";
import { afterEach, expect, test } from "vitest";
import { SyntheticAccess } from "../data/synthetic-access";
import { SyntheticViews, VIEW_EXAMPLE_DATA, VIEW_EXAMPLES } from "../data/synthetic-views";
import { VIEW_WORD } from "../words";
import { sourceFiles } from "./view-model";
import { ViewScreen, type ViewHost } from "./view";

afterEach(async () => { await act(async () => cleanup()); });
const COMPARE = VIEW_EXAMPLES.compare;
const AGENTS = [{ id: COMPARE.owner, name: "Owner agent" }, { id: "beta", name: "Beta" }, { id: "gamma", name: "Gamma" }];
const files = sourceFiles(COMPARE).map((s) => s.file);
const [mixA, , , pick, notes] = files;

async function opened(access: SyntheticAccess) {
  const core = new SyntheticViews().put(COMPARE, VIEW_EXAMPLE_DATA);
  const host: ViewHost = { open: (id) => core.open(id), edit: (e) => core.edit(e), file: async () => ({ ok: true, kind: "large", size: 1, url: null }), access, agents: AGENTS };
  render(<ViewScreen id={COMPARE.id} io={host} />);
  await screen.findByRole("heading", { name: COMPARE.title });
  const panel = screen.getByTestId("view-sharing");
  fireEvent.click(within(panel).getByText(VIEW_WORD.share));
  return panel;
}
const rows = (panel: HTMLElement) => within(panel).getAllByTestId("share-file").map((li) => `${li.querySelector(".title")!.textContent}:${li.querySelector("[data-testid=share-now]")!.textContent}${li.querySelector("[data-testid=share-result]") ? `!${li.querySelector("[data-testid=share-result]")!.textContent}` : ""}`);
const tick = (panel: HTMLElement, name: string) => fireEvent.click(within(panel).getAllByTestId("share-file").find((li) => li.querySelector(".title")!.textContent === name)!.querySelector("input")!);

test("the panel offers the sources' files under the view's own names, never the definition, and no gone file; never the view's agent", async () => {
  const access = new SyntheticAccess(files, [{ at: notes, agent: "beta", can: "read", by: "owner" }]);
  const panel = await opened(access);
  await waitFor(() => expect(rows(panel)).toEqual(["1:", "2:", "pick.json:", "notes.json:읽기"]));
  expect(within(panel).getAllByRole("option").map((o) => o.textContent)).toEqual(["Beta", "Gamma"]);
  expect(panel.textContent).not.toContain("view.json");
  expect(panel.textContent).not.toContain("mix-");
});

test("a refusal in the middle shows as part done, the row that failed says so, and nothing else is touched", async () => {
  const access = new SyntheticAccess(files, [{ at: pick, agent: "gamma", can: "edit", by: "owner" }]);
  access.faults = [{ at: 2, kind: "refuse", code: "unknown_agent" }];
  const panel = await opened(access);
  await waitFor(() => expect(within(panel).getAllByTestId("share-now").some((n) => n.textContent === VIEW_WORD.unchecked)).toBe(false));
  tick(panel, "1"); tick(panel, "pick.json"); tick(panel, "notes.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowEdit }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareSome));
  expect(rows(panel)).toEqual(["1:편집", "2:", `pick.json:!${VIEW_WORD.shareNone}`, "notes.json:편집"]);
  expect(access.writes.map((w) => `${w.at.path.split("/").pop()} ${w.agent}`)).toEqual(["mix-a.wav beta", "notes.json beta"]);
  expect(access.now(pick, "gamma")).toBe("edit");
});

test("an answer lost after the core wrote reads back as done; taking back touches only the chosen files", async () => {
  const access = new SyntheticAccess(files, [{ at: notes, agent: "beta", can: "read", by: "owner" }]);
  access.faults = [{ at: 1, kind: "lose" }];
  const panel = await opened(access);
  await waitFor(() => expect(within(panel).getAllByTestId("share-now").some((n) => n.textContent === VIEW_WORD.unchecked)).toBe(false));
  tick(panel, "1"); tick(panel, "pick.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowRead }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareAll));
  expect(rows(panel)).toEqual(["1:읽기", "2:", "pick.json:읽기", "notes.json:읽기"]);
  expect(access.writes).toHaveLength(2);
  tick(panel, "1");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.revoke }));
  await waitFor(() => expect(rows(panel)).toEqual(["1:읽기", "2:", "pick.json:", "notes.json:읽기"]));
  expect([access.now(mixA, "beta"), access.now(pick, "beta"), access.now(notes, "beta")]).toEqual(["read", null, "read"]);
});

test("from a device that is not the owner's every file says it cannot be changed here, and none is", async () => {
  const access = new SyntheticAccess(files);
  access.faults = [{ at: 1, kind: "refuse", code: "not_owner_device" }, { at: 2, kind: "refuse", code: "not_owner_device" }];
  const panel = await opened(access);
  await waitFor(() => expect(within(panel).getAllByTestId("share-now").some((n) => n.textContent === VIEW_WORD.unchecked)).toBe(false));
  tick(panel, "pick.json"); tick(panel, "notes.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowEdit }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareNone));
  expect(rows(panel)).toEqual(["1:", "2:", `pick.json:!${VIEW_WORD.notOwnerDevice}`, `notes.json:!${VIEW_WORD.notOwnerDevice}`]);
  expect(access.writes).toHaveLength(0);
});

test("a file made again at its path after the panel read it: that row says so and nothing is allowed; pressed again, it is", async () => {
  const access = new SyntheticAccess(files);
  const panel = await opened(access);
  await waitFor(() => expect(within(panel).getAllByTestId("share-now").some((n) => n.textContent === VIEW_WORD.unchecked)).toBe(false));
  access.remake(notes);
  tick(panel, "pick.json"); tick(panel, "notes.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowRead }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareSome));
  expect(rows(panel)).toEqual(["1:", "2:", "pick.json:읽기", `notes.json:!${VIEW_WORD.fileReplaced}`]);
  expect(access.now(notes, "beta")).toBeNull();
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowRead }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareAll));
  expect(access.now(notes, "beta")).toBe("read");
});

test("a goal's result reads as such for its agent, and is not taken back", async () => {
  const access = new SyntheticAccess(files, [{ at: mixA, agent: "beta", can: "read", by: "goal" }]);
  const panel = await opened(access);
  await waitFor(() => expect(rows(panel)[0]).toBe(`1:${VIEW_WORD.goalResult}`));
  tick(panel, "1");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.revoke }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareAll));
  expect([rows(panel)[0], access.writes.length]).toEqual([`1:${VIEW_WORD.goalResult}`, 0]);
});

test("a chosen file whose access could not be read is never counted as done: taking back reports none, and nothing is sent for it", async () => {
  const access = new SyntheticAccess(files, [{ at: notes, agent: "beta", can: "edit", by: "owner" }]);
  const read = access.access.bind(access);
  access.access = async (at) => (at.path === notes.path ? { ok: false, code: "failed" } : read(at));
  const panel = await opened(access);
  await waitFor(() => expect(rows(panel)).toEqual(["1:", "2:", "pick.json:", `notes.json:${VIEW_WORD.unchecked}`]));
  tick(panel, "notes.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.revoke }));
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareNone));
  expect(rows(panel)[3]).toBe(`notes.json:${VIEW_WORD.unchecked}!${VIEW_WORD.unchecked}`);
  expect([access.writes.length, access.now(notes, "beta")]).toEqual([0, "edit"]);
});

test("the agent cannot be changed while a change of access is on its way", async () => {
  const access = new SyntheticAccess(files);
  let release!: () => void;
  const gate = new Promise<void>((r) => { release = r; }), allow = access.allow.bind(access);
  access.allow = async (...args) => { await gate; return allow(...args); };
  const panel = await opened(access);
  await waitFor(() => expect(within(panel).getAllByTestId("share-now").some((n) => n.textContent === VIEW_WORD.unchecked)).toBe(false));
  tick(panel, "pick.json");
  fireEvent.click(within(panel).getByRole("button", { name: VIEW_WORD.allowRead }));
  await waitFor(() => expect((within(panel).getByRole("combobox") as HTMLSelectElement).disabled).toBe(true));
  await act(async () => release());
  await waitFor(() => expect(within(panel).getByTestId("share-summary").textContent).toBe(VIEW_WORD.shareAll));
  expect((within(panel).getByRole("combobox") as HTMLSelectElement).disabled).toBe(false);
});
