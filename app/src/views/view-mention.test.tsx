// A message names one of its agent's views (#26): the @ list offers the agent's own views by title, the chip shows the
// title, and the message carries a reference part with the view's id, never its title.
import { act, cleanup, fireEvent, waitFor, within } from "@testing-library/preact";
import { afterEach, expect, test, vi } from "vitest";
import type { TalkRequest } from "../api/client";
import { SyntheticSource } from "../data/synthetic-source";
import { VIEW_EXAMPLES } from "../data/synthetic-views";
import { openApp, typeText } from "../test/helpers";
import { W } from "../words";

afterEach(async () => { await act(async () => cleanup()); vi.restoreAllMocks(); localStorage.clear(); });

test("the @ list offers this agent's own views by title, and a message names one by its id", async () => {
  const source = new SyntheticSource({ now: Math.floor(Date.now() / 1000) });
  source.viewCore.put({ ...VIEW_EXAMPLES.queue, id: "view_0123456789ab", owner: "ag-1", title: "Reading list" });
  source.viewCore.put({ ...VIEW_EXAMPLES.queue, id: "view_ba9876543210", owner: "ag-2", title: "Reading plan" });
  const bodies: TalkRequest[] = [], talk = source.agentTalk.bind(source);
  vi.spyOn(source, "agentTalk").mockImplementation((agent, body, signal) => { bodies.push(body); return talk(agent, body, signal); });
  const view = await openApp("#/talk/ag-1", { source });
  const box = within(view.getByTestId("agent-talk")), field = box.getByRole("textbox", { name: W.talkField }) as HTMLTextAreaElement;
  typeText(field, "Add two books @Read");
  field.setSelectionRange(field.value.length, field.value.length);
  fireEvent.keyUp(field);
  await waitFor(() => expect(box.getAllByTestId("mention-option").map((o) => o.textContent)).toEqual(["Reading list"]));
  fireEvent.click(box.getAllByTestId("mention-option")[0]);
  await waitFor(() => expect(box.getAllByTestId("attach-chip").map((c) => c.textContent)).toEqual(["Reading list"]));
  expect(view.container.textContent).not.toContain("view_");
  fireEvent.click(box.getByRole("button", { name: W.send }));
  await waitFor(() => expect(bodies).toHaveLength(1));
  expect(bodies[0].parts).toEqual([{ type: "text", text: "Add two books" }, { type: "reference", kind: "view", target: "view_0123456789ab" }]);
});
