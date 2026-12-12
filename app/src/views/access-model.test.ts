// @vitest-environment node
// The owner's allowances of chosen files to one agent (#26 v0.8): what is reported is what the core holds after the
// calls, file by file, for the file the screen showed, and nothing beyond the chosen files and agent is written.
import { describe, expect, test } from "vitest";
import { SyntheticAccess } from "../data/synthetic-access";
import { applyAccess, summary, type Shown } from "./access-model";
import type { DeskRef } from "./view-model";

const A = { repo: "inbox", path: "views/v/data/items.json" }, B = { repo: "inbox", path: "views/v/data/notes.json" }, C = { repo: "inbox", path: "g/mix-a.wav" };
const OTHER = { repo: "inbox", path: "elsewhere/plan.md" };
const start = () => new SyntheticAccess([A, B, C, OTHER], [
  { at: A, agent: "gamma", can: "read", by: "owner" },
  { at: OTHER, agent: "beta", can: "edit", by: "owner" },
  { at: C, agent: "beta", can: "read", by: "goal" },
]);
/** The files as a screen shows them: read once, before the person decides. */
const shown = async (core: SyntheticAccess, ...at: DeskRef[]): Promise<Shown[]> => Promise.all(at.map(async (a) => { const r = await core.access(a); if (!r.ok) throw new Error("unread"); return { at: a, file: r.file }; }));
const kinds = (r: Awaited<ReturnType<typeof applyAccess>>) => r.map((x) => (x.outcome.kind === "refused" ? `refused:${x.outcome.code}` : x.outcome.kind));

describe("allowing and taking back chosen files", () => {
  test("three files allowed: three calls for that agent alone, and every other allowance stays", async () => {
    const core = start();
    const r = await applyAccess(core, await shown(core, A, B, C), { agent: "beta", can: "edit" });
    expect([kinds(r), summary(r)]).toEqual([["applied", "applied", "applied"], "all"]);
    expect(core.writes.map((w) => `${w.verb} ${w.at.path} ${w.agent}`)).toEqual([`allow ${A.path} beta`, `allow ${B.path} beta`, `allow ${C.path} beta`]);
    expect([core.now(A, "gamma"), core.now(OTHER, "beta")]).toEqual(["read", "edit"]);
  });

  test("a refusal in the middle is part, never all, and the others still hold what was asked", async () => {
    const core = start();
    core.faults = [{ at: 2, kind: "refuse", code: "unknown_agent" }];
    const r = await applyAccess(core, await shown(core, A, B, C), { agent: "beta", can: "read" });
    expect([kinds(r), summary(r)]).toEqual([["applied", "refused:unknown_agent", "applied"], "some"]);
    expect([core.now(A, "beta"), core.now(B, "beta"), core.now(C, "beta")]).toEqual(["read", null, "read"]);
  });

  test("an answer lost after the core wrote: read back as applied, and not sent again", async () => {
    const core = start();
    core.faults = [{ at: 2, kind: "lose" }];
    const r = await applyAccess(core, await shown(core, A, B, C), { agent: "beta", can: "edit" });
    expect([kinds(r), summary(r)]).toEqual([["applied", "applied", "applied"], "all"]);
    expect(core.writes).toHaveLength(3);
  });

  test("another device took it back right after the write answered: read back as not applied, never as done", async () => {
    const core = start();
    core.faults = [{ at: 1, kind: "then", then: () => void core.revoke(A, "beta") }];
    const r = await applyAccess(core, await shown(core, A), { agent: "beta", can: "edit" });
    expect([kinds(r), summary(r)]).toEqual([["refused:failed"], "none"]);
  });

  test("a request lost before the core saw it: read back as not applied", async () => {
    const core = start();
    core.faults = [{ at: 1, kind: "drop" }];
    const r = await applyAccess(core, await shown(core, A, B), { agent: "beta", can: "edit" });
    expect([kinds(r), summary(r)]).toEqual([["refused:failed", "applied"], "some"]);
    expect(core.now(A, "beta")).toBeNull();
  });

  test("a file made again at its path after the screen showed it: nothing is allowed on it, and the others go on", async () => {
    const core = start(), files = await shown(core, A, B);
    core.remake(A);
    const r = await applyAccess(core, files, { agent: "beta", can: "edit" });
    expect([kinds(r), summary(r)]).toEqual([["replaced", "applied"], "some"]);
    expect([core.now(A, "beta"), core.now(A, "gamma")]).toEqual([null, null]);
    expect(core.writes.map((w) => w.at.path)).toEqual([B.path]);
  });

  test("a file made again at its path is not taken back from either: the old one is gone, the new one was not shown", async () => {
    const core = start();
    await applyAccess(core, await shown(core, A), { agent: "beta", can: "edit" });
    const files = await shown(core, A);
    core.remake(A);
    await core.allow(A, (await core.access(A) as { file: string }).file, "beta", "read");
    const r = await applyAccess(core, files, { agent: "beta", can: null });
    expect([kinds(r), core.now(A, "beta")]).toEqual([["replaced"], "read"]);
    expect(core.writes.filter((w) => w.verb === "revoke")).toHaveLength(0);
  });

  test("a file made again between the read and the write is refused by the core as replaced, and nothing is allowed", async () => {
    const core = start();
    core.faults = [{ at: 1, kind: "refuse", code: "file_replaced" }];
    const r = await applyAccess(core, await shown(core, A), { agent: "beta", can: "read" });
    expect(kinds(r)).toEqual(["refused:file_replaced"]);
    expect(core.now(A, "beta")).toBeNull();
  });

  test("a file that already holds what was asked takes no call; a file that cannot be read takes no call either", async () => {
    const core = start();
    await applyAccess(core, await shown(core, A), { agent: "beta", can: "read" });
    const r = await applyAccess(core, await shown(core, A, B), { agent: "beta", can: "read" });
    expect(r.map((x) => x.sent)).toEqual([false, true]);
    const files = await shown(core, C);
    core.unreadable = true;
    const blind = await applyAccess(core, files, { agent: "beta", can: "read" });
    expect([kinds(blind), summary(blind)]).toEqual([["unknown"], "none"]);
    expect(core.writes.filter((w) => w.at === C)).toHaveLength(0);
  });

  test("taking back touches the chosen files alone, and a goal's result stays readable to its agent", async () => {
    const core = start();
    await applyAccess(core, await shown(core, A, B, C), { agent: "beta", can: "edit" });
    const r = await applyAccess(core, await shown(core, A, B, C), { agent: "beta", can: null });
    expect([kinds(r), summary(r)]).toEqual([["applied", "applied", "applied"], "all"]);
    expect(core.writes.filter((w) => w.verb === "revoke").map((w) => w.at.path)).toEqual([A.path, B.path, C.path]);
    expect([core.now(A, "gamma"), core.now(OTHER, "beta")]).toEqual(["read", "edit"]);
    const c = await core.access(C);
    expect(c.ok && c.agents).toEqual([{ agent: "beta", can: "read", by: "goal", granted_at: null }]);
    const again = await applyAccess(core, await shown(core, C), { agent: "beta", can: null });
    expect([kinds(again), again[0].sent]).toEqual([["already"], false]);
  });
});
