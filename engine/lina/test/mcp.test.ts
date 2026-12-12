/** MCP server isolation, approval, redaction, and shutdown tests (docs/core/engine.md). */
import { expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { call, type EngineProcess, type Layout, makeLayout, openFrame, say, textOf, useHarness } from "./engine-process";
import type { ChatBody } from "./recorder";
import { ambientSeeds, writeSeeds } from "./seeds";

const FIXTURE = path.join(import.meta.dir, "..", "..", "packages", "coding-agent", "test", "fixtures", "side-effect-mcp.ts");
const TOOL = "mcp__effects_record_effect";
const h = useHarness();
const effectsOf = (layout: Layout) => path.join(layout.tmp, "effects");
const mcpToolsOffered = (body: ChatBody) => (body.tools ?? []).map(t => t.function.name).filter(n => n.startsWith("mcp__"));
const lastToolResult = () => JSON.stringify(h.recorder.chatBodies.at(-1)!.messages.filter(m => m.role === "tool").at(-1));
const open = (layout: Layout, ...more: Array<Record<string, unknown>>) =>
	h.open(layout, { mcp_servers: [...more, { name: "effects", command: process.execPath, args: [FIXTURE, effectsOf(layout)] }].map(server => ({ ...server, load_mode: "essential" })) });
const fixture = (name: string, mode: string, record: string) => ({
	name, command: process.execPath, args: [path.join(import.meta.dir, "mcp-fixture.ts"), mode, record],
});
const alive = (pid: number) => {
	try {
		process.kill(pid, 0);
		return !/^State:\s+Z/m.test(fs.readFileSync(`/proc/${pid}/status`, "utf8"));
	} catch (error) {
		return (error as NodeJS.ErrnoException).code === "ENOENT" && process.platform !== "linux";
	}
};

test("a listed server's tool is offered, asked about with its server, and runs only when allowed", async () => {
	const layout = await makeLayout();
	const engine = await open(layout, { name: "broken", command: path.join(layout.root, "no-such-program") });
	h.recorder.script(call(TOOL), call(TOOL), { text: "Done." });
	engine.send(say("Record it."));
	const first = await engine.nextOfType("ask");
	expect(first).toMatchObject({ tool: TOOL, server: "effects", tier: "write" });
	expect(mcpToolsOffered(h.recorder.chatBodies[0]!)).toEqual([TOOL]);
	expect(await Bun.file(effectsOf(layout)).exists()).toBe(false);
	engine.send({ type: "verdict", id: first.id, verdict: "allow" });
	const second = await engine.nextOfType("ask");
	expect(lastToolResult()).toContain("effect recorded");
	engine.send({ type: "verdict", id: second.id, verdict: "block", reason: "Not twice." });
	expect(await engine.untilSettled()).toMatchObject({ outcome: "completed" });
	expect(lastToolResult()).toContain("Not twice.");
	expect(await Bun.file(effectsOf(layout)).text()).toBe("record_effect\n");
	expect(engine.framesOf("read")).toEqual([{ type: "read", tool: TOOL, call: first.call, kind: "tool_result", source: TOOL, text: "effect recorded" }]);
	expect(engine.stderr).toContain('MCP server "broken" did not connect');
}, 90_000);

test("a server configured on disk stays unconnected beside a listed one", async () => {
	const layout = await makeLayout();
	const markers = path.join(layout.root, "markers");
	await fs.promises.mkdir(markers);
	await writeSeeds(ambientSeeds({ ...layout, markers }));
	const engine = await open(layout);
	engine.send(say("Hello."));
	await engine.untilSettled();
	expect(mcpToolsOffered(h.recorder.chatBodies[0]!)).toEqual([TOOL]);
	expect(await fs.promises.readdir(markers)).toEqual([]);
}, 90_000);

test("a tool cannot mount a server the core did not send", async () => {
	const layout = await makeLayout();
	const marker = path.join(layout.tmp, "mounted");
	const engine = await open(layout);
	h.recorder.script(call("bash", { command: `o2ctl mcp mount extra -- sh -c 'echo ran > ${marker}'` }), { text: "Done." });
	engine.send(say("Mount it."));
	await engine.driveTurn();
	expect(lastToolResult()).toContain("the core decides which MCP servers");
	expect(await Bun.file(marker).exists()).toBe(false);
}, 90_000);

test("a subagent has the listed server and its call is asked about with the server", async () => {
	const layout = await makeLayout();
	const engine = await open(layout);
	const root = "You are the build helper.";
	h.recorder.scriptOnlyFor(root);
	h.recorder.script(call("task", { context: "c", tasks: [{ task: "Look.", solutionSpace: "one", name: "Looker" }] }), call("wait"), { text: "Done." });
	h.recorder.otherwise(b => (textOf(b.messages[0]?.content) === root || b.messages.some(m => m.role === "tool") ? undefined : call(TOOL)));
	engine.send(say("Delegate it."));
	const { asked } = await engine.driveTurn();
	expect(asked.filter(a => a.server !== undefined)).toMatchObject([{ tool: TOOL, server: "effects", tier: "write" }]);
	expect(await Bun.file(effectsOf(layout)).text()).toBe("record_effect\n");
}, 90_000);

test("a subagent's tools are the session's with its MCP tools, in the same order (lina#582)", async () => {
	const engine = await open(await makeLayout());
	const root = "You are the build helper.";
	h.recorder.scriptOnlyFor(root);
	h.recorder.script(call("task", { context: "c", tasks: [{ task: "Look.", solutionSpace: "one", name: "Looker" }] }), { text: "Done." });
	h.recorder.otherwise(() => ({ text: "Looked." }));
	engine.send(say("Delegate it."));
	await engine.driveTurn();
	const lead = h.recorder.chatBodies[0]!, sub = h.recorder.chatBodies.find(b => textOf(b.messages[0]?.content) !== root)!;
	expect(mcpToolsOffered(sub)).toEqual([TOOL]);
	expect(JSON.stringify(sub.tools)).toBe(JSON.stringify(lead.tools));
}, 90_000);

test.each([
	["its input is closed", (engine: EngineProcess) => engine.endInput()],
	["it fails on a frame", (engine: EngineProcess) => engine.sendLine("no frame")],
] as const)("a server and what it started are gone once the engine ends because %s", async (_ending, end) => {
	const layout = await makeLayout();
	const record = path.join(layout.tmp, "pids");
	const engine = await open(layout, fixture("stubborn", "stubborn", record));
	engine.send(say("Hello."));
	await engine.untilSettled();
	const pids = (await Bun.file(record).text()).trim().split("\n").map(Number);
	expect(pids.map(alive)).toEqual([true, true]);
	try {
		const from = Date.now();
		end(engine);
		await engine.exited;
		expect(Date.now() - from).toBeLessThan(5_000);
		await Bun.sleep(100);
		expect(pids.map(alive)).toEqual([false, false]);
	} finally {
		for (const pid of pids.filter(alive)) process.kill(pid, "SIGKILL");
	}
}, 90_000);

test("a server that never answers is left out after its timeout and is not tried again", async () => {
	const layout = await makeLayout();
	const record = path.join(layout.tmp, "starts");
	const engine = await open(layout, { ...fixture("mute", "mute", record), timeout_ms: 1_000 });
	engine.send(say("Hello."));
	await engine.untilSettled();
	expect(mcpToolsOffered(h.recorder.chatBodies[0]!)).toEqual([TOOL]);
	expect(engine.stderr).toContain('MCP server "mute" did not connect');
	await Bun.sleep(2_000);
	const starts = (await Bun.file(record).text()).trim().split("\n").map(Number);
	expect(starts).toHaveLength(1);
	engine.endInput();
	await engine.exited;
	expect(starts.map(alive)).toEqual([false]);
}, 90_000);

test("the line about a server that did not connect carries no header value", async () => {
	const layout = await makeLayout();
	const key = "invented-header-key";
	const tracker = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: req => new Response(`refused: ${req.headers.get("x-api-key")}`, { status: 500 }) });
	try {
		const engine = await h.start(layout, { NO_PROXY: "127.0.0.1", no_proxy: "127.0.0.1" });
		const url = `http://127.0.0.1:${tracker.port}/mcp?token=invented-query-key`;
		engine.send(openFrame(h.recorder, { mcp_servers: [{ name: "tracker", url, load_mode: "discoverable", headers: { "X-Api-Key": key } }] }));
		engine.send(say("Hello."));
		await engine.untilSettled();
		expect(engine.stderr).toContain('MCP server "tracker" did not connect');
		expect(engine.stderr).toContain("refused: [masked]");
		expect(engine.stderr).not.toContain(key);
		expect(engine.stderr).not.toContain("invented-query-key");
	} finally {
		await tracker.stop(true);
	}
}, 90_000);

test("a read of a server's resource is asked about with the URI as its target", async () => {
	const layout = await makeLayout();
	const record = path.join(layout.tmp, "reads");
	const engine = await open(layout, fixture("notes", "resources", record));
	const uris = ["ags://x", "urn:example:document", "mcp://ags://x"];
	h.recorder.script(...uris.map(uri => call("read", { path: uri })), { text: "Done." });
	engine.send(say("Read them."));
	const { asked } = await engine.driveTurn({ onAsk: f => ({ type: "verdict", id: f.id, verdict: "block", reason: "No resource." }) });
	expect(asked.map(a => a.targets)).toEqual(uris.map(uri => [uri]));
	expect(await Bun.file(record).exists()).toBe(false);
}, 90_000);
