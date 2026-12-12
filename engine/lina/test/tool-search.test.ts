import { expect, test } from "bun:test";
import * as path from "node:path";
import { isToolSearch, toolCatalog } from "../tool-search";
import { call, coreLines, HOST_SEARCH, makeLayout, say, textOf, toolResult, useHarness } from "./engine-process";
import type { ChatBody } from "./recorder";

const h = useHarness();
const find = (query: string) => call("tool_search", { query });
const names = (body: ChatBody) => body.tools?.map(t => t.function.name);
const result = (body: ChatBody) => textOf(body.messages.filter(m => m.role === "tool").at(-1)?.content);
const notes = { ...HOST_SEARCH, name: "notes_find", description: "Retrieve orchard notes.", load_mode: "discoverable" };
const tools = [HOST_SEARCH, notes];

test("matching the internal name and input shape does not register another lookup", () => {
	const catalog = toolCatalog([{ name: "notes", loadMode: "discoverable" }])!;
	expect(isToolSearch(catalog.search)).toBe(true);
	expect(isToolSearch({ name: "tool_search", parameters: HOST_SEARCH.parameters })).toBe(false);
});

function expectStable(bodies: ChatBody[]) {
	const first = bodies[0]!;
	for (const body of bodies) {
		expect(JSON.stringify(body.tools)).toBe(JSON.stringify(first.tools));
		expect(JSON.stringify(body.messages.slice(0, first.messages.length))).toBe(JSON.stringify(first.messages));
	}
}

test("a search adds the host schema at the end and its call still goes to the core", async () => {
	const layout = await makeLayout();
	const engine = await h.open(layout, { tools });
	h.recorder.script(find("not_offered"), find("orchard"), call("notes_find", { query: "fruit" }), { text: "Done." });
	engine.send(say("Find fruit."));
	const { calls, settled } = await engine.driveTurn({ onCall: f => toolResult(f.id, "Found apples.") });
	expect(settled.outcome).toBe("completed");
	expect(calls).toMatchObject([{ tool: "notes_find", arguments: { query: "fruit" } }]);
	expect(engine.framesOf("unasked")).toEqual([]);
	expect(engine.framesOf("ask").map(f => f.tool)).toEqual(["tool_search", "tool_search"]);
	const bodies = h.recorder.chatBodies;
	expect(bodies).toHaveLength(4);
	expect(names(bodies[0]!)).toEqual(expect.arrayContaining(["search", "tool_search"]));
	expect(names(bodies[0]!)).not.toContain("notes_find");
	expect(JSON.stringify(bodies[0]!.tools)).toContain("notes_find");
	expect(JSON.stringify(bodies[0]!)).not.toContain("Retrieve orchard notes.");
	expect(JSON.parse(result(bodies[1]!))).toEqual({ matches: [] });
	expect(JSON.parse(result(bodies[2]!))).toMatchObject({ name: notes.name, description: notes.description, parameters: notes.parameters });
	expect(result(bodies[3]!)).toContain("Found apples.");
	expectStable(bodies);
	engine.endInput();
	await engine.exited;
	const next = await h.open(layout, { tools }, coreLines(engine.seen));
	next.send(say("Continue."));
	expect((await next.untilSettled()).outcome).toBe("completed");
	expect(bodies).toHaveLength(5);
	expectStable(bodies);
}, 90_000);

test("an MCP override defers just that server's tool and a lookup grants no approval", async () => {
	const layout = await makeLayout();
	const fixture = path.join(import.meta.dir, "..", "..", "packages", "coding-agent", "test", "fixtures", "side-effect-mcp.ts");
	const effects = path.join(layout.tmp, "effects");
	const server = { command: process.execPath, args: [fixture, effects], load_mode: "essential" };
	const engine = await h.open(layout, { mcp_servers: [
		{ ...server, name: "one", tool_modes: { record_effect: "discoverable" } }, { ...server, name: "two" },
	] });
	const name = "mcp__one_record_effect";
	h.recorder.script(find(name), call(name), call(name), { text: "Done." });
	engine.send(say("Record it."));
	let attempts = 0;
	const turn = await engine.driveTurn({ onAsk(f) {
		if (f.tool === name && ++attempts === 1) return { type: "verdict", id: f.id, verdict: "block", reason: "Wait for approval." };
		return { type: "verdict", id: f.id, verdict: "allow" };
	} });
	expect(turn.settled.outcome).toBe("completed");
	expect(turn.asked.filter(f => f.tool === name)).toMatchObject([{ server: "one", tier: "write" }, { server: "one", tier: "write" }]);
	const bodies = h.recorder.chatBodies;
	expect(bodies).toHaveLength(4);
	expect(names(bodies[0]!)).toContain("mcp__two_record_effect");
	expect(names(bodies[0]!)).not.toContain(name);
	expect(JSON.parse(result(bodies[1]!))).toMatchObject({ name, parameters: { type: "object" } });
	expect(result(bodies[2]!)).toContain("Wait for approval.");
	expect(result(bodies[3]!)).toContain("effect recorded");
	expect(await Bun.file(effects).text()).toBe("record_effect\n");
	expectStable(bodies);
}, 90_000);

test("a subagent shares the list and still needs the core's verdict on the tool it finds", async () => {
	const engine = await h.open(await makeLayout(), { tools });
	const root = "You are the build helper.";
	h.recorder.scriptOnlyFor(root);
	h.recorder.script(call("task", { context: "Find fruit.", tasks: [{ task: "Check the notes.", solutionSpace: "one", name: "Notes" }] }), { text: "Done." });
	h.recorder.otherwise(body => {
		const count = body.messages.filter(m => m.role === "tool").length;
		if (count === 0) return call("tool_search");
		if (count === 1) return find("notes_find");
		if (count === 2) return call("notes_find", { query: "fruit" });
		return { text: "No access." };
	});
	engine.send(say("Delegate it."));
	const task = await engine.nextOfType("ask");
	expect(task.tool).toBe("task");
	engine.send({ type: "verdict", id: task.id, verdict: "allow" });
	const failed = await engine.nextOfType("unasked");
	expect(failed).toMatchObject({ tool: "tool_search", subagent: true });
	expect(typeof failed.id).toBe("string");
	engine.send({ type: "counted", id: failed.id });
	const { asked, calls } = await engine.driveTurn({
		onAsk: f => f.tool === "notes_find" ? { type: "verdict", id: f.id, verdict: "block", reason: "No access." } : { type: "verdict", id: f.id, verdict: "allow" },
		onCall: f => toolResult(f.id, "Unexpected execution"),
	});
	expect(asked.filter(f => f.subagent)).toMatchObject([{ tool: "tool_search" }, { tool: "notes_find" }]);
	expect(engine.framesOf("unasked")).toMatchObject([{ subagent: true, tool: "tool_search" }]);
	expect(calls).toEqual([]);
	const [lead, ...others] = h.recorder.chatBodies;
	for (const body of others) expect(JSON.stringify(body.tools)).toBe(JSON.stringify(lead!.tools));
	const child = others.filter(body => textOf(body.messages[0]?.content) !== root);
	expect(result(child[1]!)).toContain("query");
	expect(JSON.parse(result(child[2]!)).name).toBe("notes_find");
	expect(result(child[3]!)).toContain("No access.");
}, 90_000);

test("a malformed lookup and a blocked one each count once and return no schema", async () => {
	const engine = await h.open(await makeLayout(), { tools });
	h.recorder.script(call("tool_search"), find("notes_find"), { text: "Done." });
	engine.send(say("Find a tool."));
	const { asked, calls } = await engine.driveTurn({ onAsk: f => ({ type: "verdict", id: f.id, verdict: "block", reason: "Lookup blocked." }) });
	expect(asked).toMatchObject([{ tool: "tool_search", arguments: { query: "notes_find" }, tier: "read", targets: [] }]);
	expect(engine.framesOf("unasked")).toMatchObject([{ tool: "tool_search", arguments: {} }]);
	expect(calls).toEqual([]);
	const bodies = h.recorder.chatBodies;
	expect(result(bodies[1]!)).toContain("query");
	expect(result(bodies[2]!)).toContain("Lookup blocked.");
	expect(JSON.stringify(bodies)).not.toContain(notes.description);
	expectStable(bodies);
}, 90_000);
