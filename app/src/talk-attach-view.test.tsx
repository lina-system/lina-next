// lina#26 names a view in a message by its id. The sent message shows a chip for it and never the id.
import { cleanup, render } from "@testing-library/preact";
import { afterEach, expect, test } from "vitest";
import { SentAttachments, shownOfHistory } from "./screens/talk-attach";
import { W } from "./words";

afterEach(() => cleanup());

test("a reference to a view shows as a view chip, without its id", () => {
  const shown = shownOfHistory({ id: "m1", role: "user", content: "x", timestamp: 0, parts: [{ type: "reference", kind: "view", target: "view_3f9a1c20b7de" }, { type: "reference", kind: "file", target: "inbox/a.md" }] } as never);
  expect(shown).toEqual([{ kind: "view", id: "view_3f9a1c20b7de" }, { kind: "reference", reference: "file", target: "inbox/a.md" }]);
  const view = render(<SentAttachments agent="ag-1" shown={shown} />);
  expect(view.getAllByTestId("talk-chip").map((c) => c.textContent)).toEqual([W.talkViewReference, "inbox/a.md"]);
  expect(view.container.textContent).not.toContain("view_");
});
