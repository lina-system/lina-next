/** Wire protocol contract tests driving `lina` as a child process (docs/core/engine.md). */
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs/promises";
import * as path from "node:path";
import {
	answerOf, answersOf, call, calledIn, type Frame, HOST_SEARCH, makeLayout,
	modelSpec, openFrame, say, toolResult, useHarness, userTexts,
} from "./engine-process";
import { type ChatBody, type Recorder, SETTLE_MS } from "./recorder";
import { ambientSeeds, type SeededLayout, writeSeeds } from "./seeds";

const h = useHarness();
const nthToolJson = (i: number) => JSON.stringify(h.recorder.chatBodies[i]!.messages.at(-1));
const readCall = (p: string) => call("read", { path: p });

async function listTree(dir: string, skip: readonly string[] = []): Promise<string[]> {
	const entries = await fs.readdir(dir, { recursive: true, withFileTypes: true });
	return entries.map(e => path.relative(dir, path.join(e.parentPath, e.name))).filter(e => !skip.includes(e.split(path.sep)[0]!)).sort();
}

async function converse(seed: boolean) {
	h.recorder.reset();
	const base = await makeLayout();
	const layout: SeededLayout = { ...base, markers: path.join(base.root, "markers") };
	await fs.mkdir(layout.markers);
	await Bun.write(path.join(layout.project, "notes.txt"), "The notes.\n");
	const seeds = ambientSeeds(layout);
	if (seed) await writeSeeds(seeds);
	const treeBefore = await listTree(layout.root, ["engine-home", "tmp"]);
	const agents = seeds.filter(s => s.id.endsWith("/agents")).map(s => s.token);
	const commands = seeds.filter(s => /(commands|prompts|plugin)/.test(s.id)).map(s => s.token);
	const engine = await h.open(layout, { tools: [HOST_SEARCH] });
	const taskCall = (prefix: string, names: Array<string | undefined>) => call("task", {
		context: "Check the build.", tasks: names.map((agent, i) => ({ task: "Look.", solutionSpace: "one look", name: `Look${prefix}${i}`, ...(agent && { agent }) })),
	});
	h.recorder.scriptOnlyFor("You are the build helper.");
	h.recorder.script(call("search", { query: "build status" }), readCall("notes.txt"), taskCall("Bundled", [undefined]), call("wait"), taskCall("Seeded", agents), call("wait"), { text: "Done." });
	const settled: unknown[] = [];
	for (const text of ["Is the build green?", ...commands.map(c => `/${c} now`)]) {
		engine.send(say(text));
		settled.push((await engine.driveTurn({ onCall: f => toolResult(f.id, "The last build passed.") })).settled.outcome);
	}
	engine.kill();
	await engine.exited;
	const root = new RegExp(layout.root.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "g");
	const unrooted = <T>(v: T): T => JSON.parse(JSON.stringify(v).replace(root, "<root>").replace(/duration=\\"\d+ms\\"/g, 'duration=\\"<n>ms\\"')) as T;
	const decisions = new Set(["tool_call", "ask", "read", "settled", "error"]);
	const res = {
		bodies: unrooted(h.recorder.chatBodies.slice()), requests: h.recorder.requests.map(r => `${r.method} ${r.url}`),
		frames: unrooted(engine.seen.filter(f => decisions.has(f.type))), settled,
		ran: (await fs.readdir(layout.markers)).sort(), treeBefore, treeAfter: await listTree(layout.root, ["engine-home", "tmp"]),
	};
	await fs.rm(layout.root, { recursive: true, force: true });
	return res;
}

describe("the engine builds the model request from frames alone", () => {
	test("the system prompt reaches the model byte for byte, and nothing else is added", async () => {
		const prompt = "Be brief.  \n\tIndented ünï ✓ line   \nNo final newline";
		const engine = await h.open(await makeLayout(), { system_prompt: prompt });
		engine.send(say("what is up"));
		await engine.untilSettled();
		expect(h.recorder.chatBodies).toHaveLength(1);
		expect(h.recorder.chatBodies[0]!.messages).toEqual([{ role: "system", content: prompt }, { role: "user", content: [{ type: "text", text: "what is up" }] }]);
	}, 90_000);

	test("the model is sent the same requests whatever is on disk in the home folder, the engine home and the project", async () => {
		const [bare, seeded] = [await converse(false), await converse(true)];
		expect(bare.settled).toEqual(Array(bare.settled.length).fill("completed"));
		expect(seeded.settled).toEqual(bare.settled);
		expect(bare.bodies.length).toBeGreaterThan(4);
		expect(seeded.bodies).toEqual(bare.bodies);
		expect(seeded.requests).toEqual(bare.requests);
		expect(new Set(bare.requests)).toEqual(new Set([`POST ${h.recorder.origin}/v1/chat/completions`]));
		expect(seeded.frames).toEqual(bare.frames);
		expect(seeded.ran).toEqual([]);
		expect(seeded.treeAfter).toEqual(seeded.treeBefore);
		expect(bare.treeAfter).toEqual(bare.treeBefore);
	}, 300_000);

	test("a session that outgrows its window sends one request per turn, none of the engine's own", async () => {
		const engine = await h.open(await makeLayout(), { models: [modelSpec(h.recorder, { context_window: 40_000 })] });
		h.recorder.script({ text: "one", promptTokens: 38_000 }, { text: "two", promptTokens: 38_000 });
		engine.send(say(`first ${"filler ".repeat(30_000)}`));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		engine.send(say("second"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		expect(h.recorder.chatBodies).toHaveLength(2);
		for (const body of h.recorder.chatBodies) expect(body.messages[0]).toEqual({ role: "system", content: "You are the build helper." });
	}, 90_000);

	test.skipIf(process.platform !== "linux")("fd 1 of the engine is its stderr, not the frame channel", async () => {
		const engine = await h.open(await makeLayout());
		engine.send(say("ping"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		const fds = `/proc/${engine.pid}/fd`;
		expect(await fs.readlink(`${fds}/1`)).toBe(await fs.readlink(`${fds}/2`));
	}, 90_000);

	test.each(["low", "medium", "none"])("a session opened at %s asks the model at %s", async effort => {
		const engine = await h.open(await makeLayout(), { models: [modelSpec(h.recorder, { reasoning: true })], effort });
		engine.send(say("ping"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		expect(h.recorder.chatBodies).toHaveLength(1);
		expect(h.recorder.chatBodies[0]!.reasoning_effort).toBe(effort);
	}, 90_000);

	test("an open sends no request and opens no connection until the person speaks", async () => {
		const connectionsBefore = h.recorder.connections();
		const engine = await h.open(await makeLayout());
		await Bun.sleep(SETTLE_MS);
		expect(h.recorder.requests).toEqual([]);
		expect(h.recorder.connections() - connectionsBefore).toBe(0);
		engine.send(say("ping"));
		await engine.untilSettled();
		expect(`${h.recorder.requests[0]?.method} ${h.recorder.requests[0]?.url}`).toMatch(/^POST .*\/chat\/completions$/);
	}, 90_000);
});

describe("a turn crosses the wire", () => {
	test("the model request offers every essential host tool of the open", async () => {
		const names = ["artifact", "clarify", "open", "plan", "remember", "search", "todo_open"];
		const engine = await h.open(await makeLayout(), { tools: names.map(name => ({ ...HOST_SEARCH, name })) });
		engine.send(say("what is up"));
		await engine.untilSettled();
		expect((h.recorder.chatBodies[0]!.tools as Array<{ function: { name: string } }>).map(t => t.function.name)).toEqual(expect.arrayContaining(names));
	}, 90_000);

	test("a host tool call is answered by the core, and the answer reaches the model", async () => {
		const engine = await h.open(await makeLayout(), { tools: [HOST_SEARCH] });
		h.recorder.script(call("search", { query: "build status" }), { text: "The build passed." });
		engine.send(say("Is the build green?"));
		const tc = await engine.nextOfType("tool_call");
		expect(tc).toMatchObject({ tool: "search", arguments: { query: "build status" } });
		engine.send(toolResult(tc.id, "The last build passed."));
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "completed" });
		const kinds = engine.seen.map(f => f.type);
		expect(kinds[0]).toBe("hello");
		expect(kinds.indexOf("line")).toBeGreaterThan(0);
		expect(kinds.indexOf("line")).toBeLessThan(kinds.indexOf("tool_call"));
		expect(answerOf(engine.seen)).toBe("The build passed.");
		const usages = engine.framesOf("usage");
		expect(usages).toHaveLength(2);
		expect(usages.at(-1)).toEqual({
			type: "usage", model: "recorded-model", input: 11, output: 3, cache_read: 0, cache_write: 0,
			started_at: expect.any(Number), duration_ms: expect.any(Number), first_token_ms: expect.any(Number), failed: false,
		});
		expect(engine.framesOf("line").map(f => JSON.parse(String(f.line))).some(l => l.type === "message" && l.message?.role === "user")).toBe(true);
		expect(tc.call).toBe(calledIn(engine.seen)[0]);
		expect(h.recorder.chatBodies).toHaveLength(2);
		expect(h.recorder.chatBodies[1]!.messages.at(-1)).toMatchObject({ role: "tool", content: "The last build passed." });
	}, 90_000);

	test("an argument a host tool's schema does not allow is refused by name, and the call never runs without it", async () => {
		const parameters = { type: "object", additionalProperties: false, required: ["query"], properties: { query: { type: "string" }, needs: { type: "object", additionalProperties: false, properties: { os: { type: "string" } } } } };
		const engine = await h.open(await makeLayout(), { tools: [{ ...HOST_SEARCH, parameters }] });
		h.recorder.script(call("search", { query: "build status", needs: { cpus: 8 } }), call("search", { query: "build status", depth: 2 }), { text: "Both were refused." });
		engine.send(say("Is the build green?"));
		const { calls } = await engine.driveTurn({ onCall: f => toolResult(f.id, "The last build passed.") });
		expect(calls).toEqual([]);
		const refusals = h.recorder.chatBodies[2]!.messages.filter(m => m.role === "tool").map(m => String(m.content));
		expect(refusals).toHaveLength(2);
		expect(refusals[0]).toContain("cpus");
		expect(refusals[1]).toContain("depth");
	}, 90_000);

	test("a host tool call waits for the command before it in its reply, and not for another host tool call", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout, { tools: [HOST_SEARCH] });
		const marker = path.join(layout.project, "written.txt");
		const search = { name: "search", arguments: { query: "build status" } };
		h.recorder.script(
			{ parts: [{ toolCall: { name: "bash", arguments: { command: `sleep 1; echo done > ${marker}` } } }, { toolCall: search }] },
			{ parts: [{ toolCall: search }, { toolCall: search }] }, { text: "Done." },
		);
		engine.send(say("look it up"));
		const written: Array<Promise<boolean>> = [];
		const held: Frame[] = [];
		await engine.driveTurn({
			onCall: f => {
				if (h.recorder.chatBodies.length === 1) { written.push(fs.access(marker).then(() => true, () => false)); return toolResult(f.id); }
				held.push(f);
				if (held.length === 2) for (const c of held) engine.send(toolResult(c.id));
				return undefined;
			},
		});
		expect(await Promise.all(written)).toEqual([true]);
		expect(held).toHaveLength(2);
	}, 90_000);

	test("the core's verdict decides whether one of the engine's own tools runs", async () => {
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "notes.txt"), "CANARY-CONTENT\n");
		const engine = await h.open(layout);
		h.recorder.script(readCall("notes.txt"), { text: "I was refused." }, readCall("notes.txt"), { text: "Read it." });
		engine.send(say("read the notes"));
		const asked = await engine.nextOfType("ask");
		expect(asked).toMatchObject({ tool: "read", arguments: { path: "notes.txt" } });
		engine.send({ type: "verdict", id: asked.id, verdict: "block", reason: "The notes are private." });
		await engine.untilSettled();
		expect(nthToolJson(1)).toContain("The notes are private.");
		expect(nthToolJson(1)).not.toContain("CANARY-CONTENT");
		expect(engine.framesOf("read")).toEqual([]);
		engine.send(say("try again"));
		await engine.driveTurn();
		expect([asked.call, engine.framesOf("ask")[1]!.call]).toEqual(calledIn(engine.seen));
		expect(nthToolJson(3)).toContain("CANARY-CONTENT");
		expect(engine.framesOf("read")).toEqual([{ type: "read", tool: "read", call: expect.any(String), kind: "file", source: path.join(layout.project, "notes.txt"), text: "CANARY-CONTENT\n" }]);
	}, 90_000);

	test("a note on an allowing verdict follows the result of the engine's own tool", async () => {
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "notes.txt"), "CANARY-CONTENT\n");
		const engine = await h.open(layout);
		h.recorder.script(readCall("notes.txt"), { text: "Read it." });
		engine.send(say("read the notes"));
		await engine.driveTurn({ onAsk: f => ({ type: "verdict", id: f.id, verdict: "allow", note: "This call repeats an earlier one." }) });
		expect(nthToolJson(1)).toMatch(/CANARY-CONTENT[\s\S]*This call repeats an earlier one\./);
	}, 90_000);

	test("a note on a host tool's result follows its text as a second part", async () => {
		const engine = await h.open(await makeLayout(), { tools: [HOST_SEARCH] });
		h.recorder.script(call("search", { query: "build status" }), { text: "Done." });
		engine.send(say("is the build green?"));
		await engine.driveTurn({ onCall: f => ({ ...toolResult(f.id, "The last build passed."), note: "This call repeats an earlier one." }) });
		expect(nthToolJson(1)).toMatch(/The last build passed\.[\s\S]*This call repeats an earlier one\./);
	}, 90_000);

	test.each([
		["tool_result", { ...toolResult("c1"), note: 5 }],
		["verdict", { type: "verdict", id: "a1", verdict: "allow", note: 5 }],
	])("a %s frame whose note is not a string is malformed", async (_type, frame) => {
		const engine = await h.open(await makeLayout());
		engine.send(frame as Frame);
		expect(await engine.nextOfType("error")).toMatchObject({ name: "malformed" });
	}, 60_000);

	test("a read frame carries only what the tool held, and the digest of what is too large to keep", async () => {
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "long.txt"), Array.from({ length: 200_000 }, (_, n) => `entry ${n + 1} of a long log`).join("\n"));
		await Bun.write(path.join(layout.project, "blob.txt"), Buffer.alloc(3 * 1024 * 1024, 0xff));
		const engine = await h.open(layout);
		h.recorder.script(readCall("long.txt:3-4"), readCall("long.txt:5-6,1000-1001"), readCall("long.txt:900000-900001"), readCall("blob.txt:raw"), { text: "Read them." });
		engine.send(say("read them"));
		await engine.driveTurn();
		const [part, ranges, blob, ...more] = engine.framesOf("read");
		expect(more).toEqual([]);
		expect(part!.text).toContain("entry 3 of a long log");
		expect(part!.text).not.toContain("entry 1000 of a long log");
		expect(ranges!.text).toBe([5, 6, 1000, 1001].map(n => `entry ${n} of a long log`).join("\n"));
		const stored = "\ufffd".repeat(3 * 1024 * 1024);
		expect(blob).toMatchObject({ sha256: new Bun.CryptoHasher("sha256").update(stored).digest("hex"), bytes: Buffer.byteLength(stored) });
		expect(blob).not.toHaveProperty("text");
	}, 90_000);

	test("a read of an address carries what the tool rendered of it, and nothing for an image it could not show", async () => {
		using server = Bun.serve({ port: 0, fetch: req => new URL(req.url).pathname === "/a.json" ? Response.json({ name: "CANARY-NAME", other: "CANARY-OTHER" }) : new Response("not an image", { headers: { "content-type": "image/png" } }) });
		const engine = await h.start(await makeLayout(), { NO_PROXY: "127.0.0.1" });
		engine.send(openFrame(h.recorder));
		h.recorder.script(readCall(`http://127.0.0.1:${server.port}/broken.png`), readCall(`http://127.0.0.1:${server.port}/a.json?q=.name`), { text: "Read them." });
		engine.send(say("read them"));
		await engine.driveTurn();
		const [query, ...more] = engine.framesOf("read");
		expect(more).toEqual([]);
		expect(query).toMatchObject({ kind: "web_page", source: expect.stringContaining("/a.json?q=.name") });
		expect(query!.text).toContain("CANARY-NAME");
		expect(query!.text).not.toContain("CANARY-OTHER");
	}, 90_000);

	test("an ask names the tier and the resolved files the tool reports, however its arguments spell them", async () => {
		const layout = await makeLayout();
		const [vault, env, src, notes, agents] = [
			path.join(layout.home, "vault"), path.join(layout.home, ".lina", ".env"), path.join(layout.project, "src"),
			path.join(layout.project, "notes.txt"), path.join(layout.project, "AGENTS.md"),
		];
		await Promise.all([fs.mkdir(src), fs.mkdir(vault), Bun.write(env, "TOKEN=x\n"), Bun.write(notes, "The notes.\n")]);
		const tree = (folder: string) => `tree\0${folder}/`;
		const c = (tool: string, args: Record<string, unknown>, tier: string, targets?: string[]) => ({ tool, args, tier, targets });
		const list = (sep: string) => c("read", { path: `notes.txt${sep}${env}` }, "read", [path.join(layout.project, `notes.txt${sep}${env}`), notes, env]);
		const edit = (hdr: string) => c("edit", { input: `${hdr}\nPUT 1:\n+x` }, "write", [agents]);
		const cases = [
			c("read", { path: "@~/.lina/.env" }, "read", [env]), list(","), list(";"), list(" "),
			c("read", { path: "https://example.com/a" }, "read", ["https://example.com/a"]),
			c("grep", { pattern: "key", path: `src,${vault}` }, "read", [tree(src), tree(vault)]),
			c("grep", { pattern: "key", path: JSON.stringify(["src", vault]) }, "read", [tree(src), tree(vault)]),
			c("grep", { pattern: "key", path: "@~/vault" }, "read", [tree(vault)]),
			c("grep", { pattern: "key" }, "read", [tree(layout.project)]),
			c("glob", { path: `src ${vault}` }, "read", [tree(src), tree(vault)]),
			c("glob", { path: `${vault}/**/*.json` }, "read", [tree(vault)]),
			c("write", { path: "[AGENTS.md]", content: "x" }, "write", [agents]),
			c("write", { path: "@~/.lina/.env", content: "x" }, "write", [env]),
			c("edit", { input: "[notes.md#1A2B]\nPUT 1:\n+x\n[@~/.lina/.env]\nPUT 1:\n+x" }, "write", [path.join(layout.project, "notes.md"), env]),
			edit('["AGENTS.md"#1A2B]'), edit("[AGENTS.md#AUTO]"), edit("[Update File: AGENTS.md#1A2G]"), c("bash", { command: "ls" }, "exec"),
		];
		const engine = await h.open(layout);
		h.recorder.script(...cases.map(({ tool, args }) => call(tool, args)), { text: "Done." });
		engine.send(say("look"));
		const { asked } = await engine.driveTurn({ onAsk: f => ({ type: "verdict", id: f.id, verdict: "block", reason: "Not here." }) });
		expect(asked.map(({ tool, tier, targets }) => ({ tool, tier, targets }))).toEqual(cases.map(({ tool, tier, targets }) => ({ tool, tier, targets })));
	}, 120_000);

	test("the model reads a tool's result as the core masked it, and none the core did not mask", async () => {
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "notes.md"), "RAW-FILE-TEXT\n");
		const engine = await h.open(layout);
		h.recorder.script(readCall("notes.md"), call("bash", { command: "printf RA; echo W-COMMAND-OUTPUT; exit 3" }), call("bash", { command: "echo later", async: true }), readCall("notes.md"), { text: "Done." });
		const masked: string[] = [];
		let results = 0;
		engine.masks = texts => { masked.push(...texts); return ++results === 4 ? [] : texts.map(t => t.replace(/RAW/g, "MASKED")); };
		engine.send(say("read the notes"));
		await engine.driveTurn();
		expect(masked.join("\n")).toContain("RAW-FILE-TEXT");
		expect(masked.join("\n")).toContain("RAW-COMMAND-OUTPUT");
		expect(nthToolJson(1)).toContain("MASKED-FILE-TEXT");
		expect(nthToolJson(2)).toContain("MASKED-COMMAND-OUTPUT");
		expect(nthToolJson(3)).toContain("Async bash execution is disabled");
		expect(nthToolJson(4)).toContain("the core did not redact it");
		expect(JSON.stringify(h.recorder.chatBodies)).not.toContain("RAW-");
	});

	test("the image folder of a killed engine goes when the next one starts, and a running engine's stays", async () => {
		const layout = await makeLayout();
		const blobs = path.join(layout.engineHome, "blobs");
		const folders = async () => (await fs.readdir(blobs).catch(() => [])).sort();
		const has = async (engine: Awaited<ReturnType<typeof h.start>>) => {
			for (let i = 0; i < 100 && !(await folders()).includes(String(engine.pid)); i++) await Bun.sleep(50);
			return (await folders()).includes(String(engine.pid));
		};
		const [killed, running] = [await h.start(layout), await h.start(layout)];
		expect(await has(killed)).toBe(true);
		expect(await has(running)).toBe(true);
		await Promise.all([Bun.write(path.join(blobs, String(killed.pid), "left"), "an image"), Bun.write(path.join(blobs, String(running.pid), "kept"), "an image")]);
		process.kill(killed.pid, "SIGKILL");
		await killed.exited;
		expect(await folders()).toContain(String(killed.pid));
		const next = await h.start(layout);
		expect(await has(next)).toBe(true);
		expect(await folders()).toEqual([String(running.pid), String(next.pid)].sort());
		expect(await Bun.file(path.join(blobs, String(running.pid), "kept")).text()).toBe("an image");
	});

	test("a saved output a result names is masked, and another file of the session it names stays as it is", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout);
		const turn = async (command: string) => { h.recorder.script(call("bash", { command }), { text: "Done." }); engine.send(say("count")); await engine.driveTurn(); };
		const saved = async (name: string) => {
			const found = (await listTree(layout.engineHome)).filter(f => f.endsWith(path.join("local", name)));
			expect(found).toHaveLength(1);
			return path.join(layout.engineHome, found[0]!);
		};
		const masked: string[] = [];
		engine.masks = texts => { masked.push(...texts); return texts.map(t => t.replace(/RAW/g, "MASKED")); };
		await turn("seq 1 400000");
		const plan = path.join(path.dirname(await saved("0.log")), "plan.md");
		await Bun.write(plan, "RAW-PLAN-TEXT\n");
		const long = "printf RA; echo W-LONG-OUTPUT; seq 1 400000; echo see local://plan.md";
		await turn(long);
		expect(nthToolJson(h.recorder.chatBodies.length - 1)).toContain("local://1.log");
		expect(nthToolJson(h.recorder.chatBodies.length - 1)).toContain("local://plan.md");
		const first = await Bun.file(await saved("1.log")).text();
		expect(first).toContain("MASKED-LONG-OUTPUT");
		expect(first).not.toContain("RAW-");
		expect(first).toContain("\n399999\n");
		expect(await Bun.file(plan).text()).toBe("RAW-PLAN-TEXT\n");
		expect(masked.join("\n")).not.toContain("PLAN-TEXT");
		engine.masks = undefined;
		await turn(long);
		expect(await Bun.file(await saved("2.log")).text()).toBe("This output is not kept: the core did not redact it.\n");
		expect(await Bun.file(plan).text()).toBe("RAW-PLAN-TEXT\n");
	}, 120_000);

	test("a read of a missing path answers not found, never another file than the one the core judged", async () => {
		const layout = await makeLayout();
		await fs.mkdir(path.join(layout.project, "sub"));
		await Bun.write(path.join(layout.project, "sub", "notes.md"), "OTHER-FILE-TEXT\n");
		const engine = await h.open(layout);
		h.recorder.script(readCall("notes.md"), readCall("sub/notes.md"), { text: "Done." });
		engine.send(say("read the notes"));
		const { asked } = await engine.driveTurn();
		expect(asked.map(f => f.targets)).toEqual([[path.join(layout.project, "notes.md")], [path.join(layout.project, "sub", "notes.md")]]);
		expect(nthToolJson(1)).toMatch(/not found/i);
		expect(nthToolJson(1)).not.toContain("OTHER-FILE-TEXT");
		expect(nthToolJson(2)).toContain("OTHER-FILE-TEXT");
	}, 90_000);

	test("an ask names the files a read reads when execution rewrites its path before it splits a list", async () => {
		const layout = await makeLayout();
		const [a, b] = [path.join(layout.project, "a.md"), path.join(layout.project, "b.md")];
		await Promise.all([Bun.write(a, "TEXT-OF-A\n"), Bun.write(b, "TEXT-OF-B\n")]);
		const engine = await h.open(layout);
		h.recorder.script(readCall(`file://${a}%3B${b}`), readCall("a.md:conflict://1"), { text: "Done." });
		engine.send(say("read them"));
		const { asked } = await engine.driveTurn();
		expect(asked.map(f => f.targets)).toEqual([[`${a};${b}`, a, b], ["conflict://1"]]);
		expect(nthToolJson(1)).toContain("TEXT-OF-A");
		expect(nthToolJson(1)).toContain("TEXT-OF-B");
	}, 90_000);

	test("an ask names the files every part of a list reads, as execution rewrites each part before it splits it", async () => {
		const layout = await makeLayout();
		const [x, y, z, b] = [path.join(layout.project, "x.md"), path.join(layout.project, "y.md"), path.join(layout.project, "z.json"), path.join(layout.project, "b.md")];
		await Promise.all([Bun.write(x, "TEXT-OF-X\n"), Bun.write(y, "TEXT-OF-Y\n"), Bun.write(z, '{"z": "TEXT-OF-Z"}\n')]);
		const reads = [
			{ path: `a.md;file://${x}%3B${y}`, reads: [x, y], texts: ["TEXT-OF-X", "TEXT-OF-Y"] },
			{ path: `"${x};${y}"`, reads: [x, y], texts: ["TEXT-OF-X", "TEXT-OF-Y"] },
			{ path: `${x};none.md;${z}?q=what`, reads: [x, z], texts: ["TEXT-OF-X", "TEXT-OF-Z"] },
			{ path: `a.md;file://${b}%3Aconflict://1`, reads: ["conflict://1"], texts: [] },
		];
		const engine = await h.open(layout);
		h.recorder.script(...reads.map(r => readCall(r.path)), { text: "Done." });
		engine.send(say("read them"));
		const { asked } = await engine.driveTurn();
		expect(asked.map(f => f.targets)).toEqual(reads.map(r => expect.arrayContaining(r.reads)));
		for (const [i, r] of reads.entries()) for (const text of r.texts) expect(nthToolJson(i + 1)).toContain(text);
	}, 90_000);

	test("the core's verdict decides whether a subagent's tool runs, however its task is run", async () => {
		const root = "You are the build helper.";
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "notes.txt"), "CANARY-CONTENT\n");
		const engine = await h.open(layout);
		const tasks = (name: string, count: number, isolated?: boolean) => call("task", {
			context: "Check the build.", ...(isolated && { isolated }),
			tasks: Array.from({ length: count }, (_, i) => ({ task: "Look.", solutionSpace: "one look", name: `${name}${i}` })),
		});
		const wait = call("wait"), many = 12;
		h.recorder.scriptOnlyFor(root);
		h.recorder.script(tasks("Shown", 1), wait, { text: "Shown." }, tasks("One", 1), wait, tasks("Apart", 1, true), wait, tasks("Many", many), wait, { text: "Done." });
		const firstRequest = (body: ChatBody) => body.messages[0]?.content !== root && !body.messages.some(m => m.role === "tool");
		h.recorder.otherwise(body => (firstRequest(body) ? readCall("notes.txt") : undefined));
		const turn = async (text: string, verdict: Frame) => {
			engine.send(say(text));
			let count = 0;
			await engine.driveTurn({
				onAsk: f => {
					if (f.tool !== "read") return { type: "verdict", id: f.id, verdict: "allow" };
					expect(f).toMatchObject({ tier: "read", targets: [path.join(layout.project, "notes.txt")] });
					count++;
					return { ...verdict, id: f.id };
				},
			});
			return count;
		};
		expect(await turn("show the notes", { type: "verdict", verdict: "allow" })).toBe(1);
		expect(JSON.stringify(h.recorder.chatBodies)).toContain("CANARY-CONTENT");
		const allowed = h.recorder.chatBodies.length;
		const asked = await turn("check the build", { type: "verdict", verdict: "block", reason: "The notes are private." });
		const refused = h.recorder.chatBodies.slice(allowed);
		expect(refused.filter(firstRequest)).toHaveLength(1 + many);
		expect(asked).toBe(1 + many);
		expect(JSON.stringify(refused)).not.toContain("CANARY-CONTENT");
	}, 180_000);

	test("every model request of a subagent is one usage frame, marked as the subagent's", async () => {
		const root = "You are the build helper.";
		const layout = await makeLayout();
		await Bun.write(path.join(layout.project, "notes.txt"), "The notes.\n");
		const engine = await h.open(layout);
		const tasks = (names: string[]) => call("task", {
			context: "Check the build.", tasks: names.map(name => ({ task: "Look.", solutionSpace: "one look", name })),
		});
		h.recorder.scriptOnlyFor(root);
		h.recorder.script(tasks(["Quick"]), call("wait"), tasks(["Reader", "Other"]), call("wait"), tasks(["Broken"]), call("wait"), { text: "Done." });
		// The first subagent answers at once, the next two read a file first, and the model refuses the last one's request.
		let started = 0;
		h.recorder.otherwise(body => {
			if (body.messages[0]?.content === root || body.messages.some(m => m.role === "tool")) return undefined;
			started++;
			if (started === 1) return undefined;
			return started <= 3 ? readCall("notes.txt") : { status: 500, body: "{\"error\":{\"message\":\"upstream broke\"}}" };
		});
		engine.send(say("check the build"));
		await engine.driveTurn();
		const bodies = h.recorder.chatBodies, usages = engine.framesOf("usage");
		const leads = bodies.filter(b => b.messages[0]?.content === root).length;
		expect(started).toBe(4);
		expect(usages).toHaveLength(bodies.length);
		expect(usages.filter(f => f.subagent === true)).toHaveLength(bodies.length - leads);
		expect(usages.filter(f => !("subagent" in f))).toHaveLength(leads);
		expect(usages.filter(f => f.failed === true && f.subagent === true)).toHaveLength(1);
	}, 180_000);

	test("every file a subagent reads is a read frame under the task call that started it", async () => {
		const root = "You are the build helper.";
		const layout = await makeLayout();
		const files = { First: "first.txt", Second: "second.txt" };
		for (const file of Object.values(files)) await Bun.write(path.join(layout.project, file), `Inside ${file}\n`);
		const engine = await h.open(layout);
		h.recorder.scriptOnlyFor(root);
		h.recorder.script(call("task", {
			context: "Check the notes.", tasks: Object.keys(files).map(name => ({ task: `Read ${name}.`, solutionSpace: "one look", name })),
		}), call("wait"), { text: "Done." });
		h.recorder.otherwise(body => {
			if (body.messages[0]?.content === root || body.messages.some(m => m.role === "tool")) return undefined;
			const mine = Object.entries(files).find(([name]) => JSON.stringify(body.messages).includes(`Read ${name}.`));
			return mine && readCall(mine[1]);
		});
		engine.send(say("check the notes"));
		await engine.driveTurn();
		const task = engine.framesOf("ask").find(f => f.tool === "task");
		expect(task).toBeDefined();
		const frames = engine.framesOf("read").sort((a, b) => String(a.source).localeCompare(String(b.source)));
		expect(frames).toEqual(Object.values(files).map(file => ({
			type: "read", tool: "read", call: task!.call, kind: "file", source: path.join(layout.project, file), text: `Inside ${file}\n`,
		})));
	}, 180_000);

	test("stop ends a running turn with settled stopped, and the next say still works", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ neverEnds: "I am thinking" }, { text: "Back again." });
		engine.send(say("start"));
		await engine.nextOfType("piece");
		engine.send({ type: "stop" });
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "stopped" });
		engine.send(say("again"));
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "completed" });
		expect(answerOf(engine.seen.slice(engine.seen.findIndex(f => f.type === "settled") + 1))).toBe("Back again.");
	}, 90_000);

	test("a say sent right behind a stop starts its own turn", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ neverEnds: "working" }, { text: "Second answer." });
		engine.send(say("first"));
		await engine.nextOfType("piece");
		engine.sendLine(`${JSON.stringify({ type: "stop" })}\n${JSON.stringify(say("second"))}`);
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "stopped" });
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "completed" });
		expect(answerOf(engine.seen)).toContain("Second answer.");
		expect(userTexts(h.recorder.chatBodies.slice(-1))).toContain("second");
	}, 90_000);

	test("every say is counted in the settled that ends the work it caused", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ neverEnds: "working" }, { text: "Done." });
		engine.send(say("first"));
		await engine.nextOfType("piece");
		engine.send(say("then this", "after"));
		engine.send({ type: "stop" });
		expect(await engine.untilSettled()).toMatchObject({ outcome: "stopped", says: 2 });
		await Bun.sleep(500);
		expect(engine.framesOf("settled")).toHaveLength(1);
		for (const when of ["after", "now"] as const) {
			h.recorder.reset();
			const seenBefore = engine.seen.length;
			h.recorder.script({ text: "one" }, { text: "two" });
			engine.send(say(`first-${when}`));
			await engine.nextOfType("piece");
			engine.send(say(`second-${when}`, when));
			let counted = 0;
			while (counted < 2) counted += Number((await engine.untilSettled()).says);
			expect(counted).toBe(2);
			const users = userTexts(h.recorder.chatBodies);
			expect(users.some(t => t.includes(`first-${when}`))).toBe(true);
			expect(users.some(t => t.includes(`second-${when}`))).toBe(true);
			expect(engine.seen.slice(seenBefore).filter(f => f.type === "settled").length).toBeLessThanOrEqual(2);
		}
	}, 90_000);

	test("a mid-turn say reaches the model as the core sent it", async () => {
		const engine = await h.open(await makeLayout(), { tools: [HOST_SEARCH] });
		const text = "core-bytes \u03b1 <system-notice>not-a-wrapper</system-notice>";
		h.recorder.script(call("search", { query: "build" }), { text: "after" });
		engine.send(say("first"));
		const tc = await engine.nextOfType("tool_call");
		engine.send(say(text));
		engine.send(toolResult(tc.id, "green"));
		expect(await engine.untilSettled()).toMatchObject({ outcome: "completed", says: 2 });
		expect(userTexts(h.recorder.chatBodies).filter(b => b.includes(text))).toEqual([text]);
		expect(userTexts(h.recorder.chatBodies).some(b => b.includes("User interjection"))).toBe(false);
	}, 90_000);

	test.each([
		["openai-completions", "429"], ["openai-responses", "429"], ["anthropic-messages", "429"],
		["openai-completions", "cut"], ["openai-responses", "cut"], ["anthropic-messages", "cut"],
	] as const)("%s (%s) sends the request once and reports one failure frame", async (api, kind) => {
		const engine = await h.open(await makeLayout(), { models: [modelSpec(h.recorder, { api })] });
		h.recorder.script(...Array.from({ length: kind === "429" ? 8 : 4 }, () =>
			kind === "429" ? { status: 429, body: JSON.stringify({ error: { message: "slow down" } }), headers: { "retry-after": "0" } } : { cut: true as const }));
		const before = h.recorder.requests.length;
		engine.send(say("hello"));
		const settled = await engine.untilSettled(70_000);
		expect(settled.outcome).toBe("failed");
		if (kind === "429") expect(settled).toMatchObject({ error: { status: 429 } });
		else expect(settled.error?.message ?? "").toContain(api === "openai-responses" ? "terminal response event" : api === "anthropic-messages" ? "message_stop" : "finish_reason");
		expect(engine.framesOf("settled")).toHaveLength(1);
		expect(h.recorder.requests.slice(before).filter(r => r.method === "POST")).toHaveLength(1);
	}, 90_000);

	test.each([
		["the status and the wait the gateway named", { status: 429, body: JSON.stringify({ error: { message: "slow down" } }), headers: { "retry-after": "120" } }, 120_000],
		["rounded fractional retryDelay hints up to a non-negative integer", { status: 429, body: JSON.stringify({ error: { message: 'Quota exceeded. "retryDelay": "34.074824224s"' } }) }, 34_075],
	] as const)("a failed model call settles failed with %s", async (_name, reply, retry_after_ms) => {
		const engine = await h.open(await makeLayout());
		h.recorder.script(...Array.from({ length: 8 }, () => reply));
		engine.send(say("hello"));
		expect(await engine.untilSettled(80_000)).toMatchObject({ outcome: "failed", error: { status: 429, retry_after_ms } });
	}, 120_000);
});

describe("retry", () => {
	test("runs a failed turn again with no second user message", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ status: 503, body: '{"error":{"message":"busy"}}' }, { text: "Done." });
		engine.send(say("what is up"));
		expect((await engine.untilSettled()).outcome).toBe("failed");
		engine.send({ type: "retry" });
		expect(await engine.untilSettled()).toEqual({ type: "settled", says: 1, outcome: "completed" });
		expect(h.recorder.chatBodies).toHaveLength(2);
		expect(h.recorder.chatBodies[1]!.messages).toEqual(h.recorder.chatBodies[0]!.messages);
	}, 90_000);

	test("does not run again a tool call that already ran, even one that failed", async () => {
		const engine = await h.open(await makeLayout(), { tools: [{ ...HOST_SEARCH, description: "Searches.", parameters: { type: "object", properties: {} } }] });
		h.recorder.script(call("search"), { status: 503, body: '{"error":{"message":"busy"}}' }, { text: "Done." });
		engine.send(say("look it up"));
		const tc = await engine.nextOfType("tool_call");
		expect(engine.framesOf("usage")).toHaveLength(1);
		engine.send(toolResult(tc.id, "no such index", true));
		expect((await engine.untilSettled()).outcome).toBe("failed");
		engine.send({ type: "retry" });
		expect((await engine.untilSettled()).outcome).toBe("completed");
		expect(engine.framesOf("tool_call")).toHaveLength(1);
		expect(h.recorder.chatBodies).toHaveLength(3);
	}, 90_000);

	test("is answered at once when nothing failed", async () => {
		const engine = await h.open(await makeLayout());
		engine.send({ type: "retry" });
		const settled = await engine.untilSettled();
		expect([settled.says, settled.outcome]).toEqual([1, "failed"]);
		expect(h.recorder.chatBodies).toHaveLength(0);
	}, 90_000);
});

describe("the core can name a turn's rows from the frames", () => {
	test("the notes of a say lead its user message, and a say without notes carries none", async () => {
		const engine = await h.open(await makeLayout());
		engine.send({ ...say("first"), notes: "Today is Monday.\nThe model is fast." });
		await engine.untilSettled();
		engine.send(say("second"));
		await engine.untilSettled();
		expect(h.recorder.chatBodies).toHaveLength(2);
		expect(userTexts(h.recorder.chatBodies.slice(1))).toEqual(["Today is Monday.\nThe model is fast.\n\nfirst", "second"]);
	}, 90_000);

	test("every piece names the stored message it belongs to, and its pieces are that message's text", async () => {
		const engine = await h.open(await makeLayout(), { tools: [HOST_SEARCH] });
		h.recorder.script({ parts: [{ text: "Looking." }, call("search", { query: "build" }), { text: "Wait." }] }, { text: "The build passed." });
		engine.send(say("Is the build green?"));
		engine.send(toolResult((await engine.nextOfType("tool_call")).id, "green"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		const streamed = new Map<string, string>();
		for (const f of engine.framesOf("piece")) streamed.set(String(f.answer), (streamed.get(String(f.answer)) ?? "") + String(f.text));
		const stored = answersOf(engine.seen);
		expect(stored.map(a => a.text)).toEqual(["Looking.\nWait.", "The build passed."]);
		expect(streamed).toEqual(new Map(stored.map(a => [String(a.timestamp), a.text])));
		const usage = engine.framesOf("usage");
		expect(usage.map(f => f.started_at)).toEqual(stored.map(a => a.timestamp));
		for (const frame of usage) {
			expect(frame.failed).toBe(false);
			expect(frame.first_token_ms).toBeGreaterThanOrEqual(0);
			expect(frame.duration_ms).toBeGreaterThanOrEqual(Number(frame.first_token_ms));
		}
	}, 90_000);

	test("backward clock steps during a model call clamp usage durations to 0", async () => {
		const layout = await makeLayout();
		const preload = path.join(layout.tmp, "clock-step-back.ts");
		await Bun.write(preload, [
			"const realNow = Date.now.bind(Date), realFetch = globalThis.fetch; let offsetMs = 0;",
			"Date.now = () => realNow() - offsetMs;",
			'globalThis.fetch = Object.assign(((i, init) => { const u = typeof i === "string" ? i : i instanceof URL ? i.href : i.url; if (u.endsWith("/chat/completions")) offsetMs = 60_000; return realFetch(i, init); }) as typeof fetch, { preconnect: realFetch.preconnect });',
		].join("\n"));
		const engine = await h.start(layout, {}, { preload });
		engine.send(openFrame(h.recorder));
		h.recorder.script({ text: "Backward clock." });
		engine.send(say("hello"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		const usage = engine.framesOf("usage");
		expect(usage).toHaveLength(1);
		expect(usage[0]).toMatchObject({ type: "usage", duration_ms: 0, first_token_ms: 0, failed: false });
	}, 90_000);

	test("a failed call and a stopped one still send their usage, and only the failed one is failed", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ status: 503, body: JSON.stringify({ error: { message: "overloaded" } }) }, { neverEnds: "I am" });
		engine.send(say("hello"));
		expect((await engine.untilSettled()).outcome).toBe("failed");
		engine.send(say("again"));
		await engine.nextOfType("piece");
		engine.send({ type: "stop" });
		expect((await engine.untilSettled()).outcome).toBe("stopped");
		const stored = answersOf(engine.seen);
		expect(stored.map(a => a.stopReason)).toEqual(["error", "aborted"]);
		const usage = engine.framesOf("usage");
		expect(usage.map(({ started_at, failed }) => ({ started_at, failed }))).toEqual([{ started_at: stored[0]!.timestamp, failed: true }, { started_at: stored[1]!.timestamp, failed: false }]);
		expect(engine.framesOf("piece").map(f => f.answer)).toEqual([String(stored[1]!.timestamp)]);
		expect(usage[0]!.first_token_ms).toBeUndefined();
		expect(usage[1]!.first_token_ms).toBeGreaterThanOrEqual(0);
	}, 90_000);
});

describe("a failed model call is the core's to retry", () => {
	test("a 503 is sent once, and the core sees settled failed with its status", async () => {
		const engine = await h.open(await makeLayout());
		h.recorder.script({ status: 503, body: JSON.stringify({ error: { message: "overloaded" } }) }, { text: "Too late." });
		engine.send(say("hello"));
		expect(await engine.untilSettled()).toMatchObject({ outcome: "failed", error: { status: 503 } });
		expect(h.recorder.chatBodies).toHaveLength(1);
	}, 90_000);
});

describe("a frame the engine cannot take ends the session with a named error", () => {
	test.each([
		["a line that is not a frame", "malformed", () => "this is not json"],
		["a frame of an unknown type", "unknown_frame", () => JSON.stringify({ type: "pause" })],
		["an open of another version", "version", (r: Recorder) => JSON.stringify({ ...openFrame(r), version: 2 })],
		["an open with an effort the engine does not know", "malformed", (r: Recorder) => JSON.stringify({ ...openFrame(r), effort: "extreme" })],
	])("%s gives %s and a non-zero exit", async (_name, errorName, line) => {
		const engine = await h.start(await makeLayout());
		engine.sendLine(line(h.recorder));
		expect(await engine.next()).toMatchObject({ type: "error", name: errorName });
		expect(await engine.exited).not.toBe(0);
	}, 60_000);

	test("a missing LINA_ENGINE_HOME gives failed, and the end of input exits 0", async () => {
		const layout = await makeLayout();
		const homeless = await h.start(layout, { LINA_ENGINE_HOME: undefined });
		expect(await homeless.next()).toMatchObject({ type: "error", name: "failed" });
		expect(await homeless.exited).not.toBe(0);
		const engine = await h.open(layout);
		engine.endInput();
		expect(await engine.exited).toBe(0);
	}, 60_000);
});

describe("images", () => {
	const url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAMgAAADICAAAAACIM/FCAAAAPUlEQVR42u3BAQ0AAADCoPdPbQ8HFAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA8GadCAAB3hpU3AAAAABJRU5ErkJgggAA";
	const sees = (body: ChatBody) => JSON.stringify(body.messages).includes(url);

	test("a refused request with images says so, and its retry without them sends none", async () => {
		const engine = await h.open(await makeLayout(), { models: [modelSpec(h.recorder, { images: true })] });
		h.recorder.script({ status: 400, body: JSON.stringify({ error: { message: "no images" } }) });
		engine.send({ ...say("What is this?"), images: [url] });
		expect(await engine.untilSettled()).toMatchObject({ outcome: "failed", error: { status: 400, images: true } });
		engine.send({ type: "retry", images: false });
		expect((await engine.untilSettled()).outcome).toBe("completed");
		expect(h.recorder.chatBodies.map(sees)).toEqual([true, false]);
	}, 90_000);

	test("a retry without images read during a turn holds for the requests after it", async () => {
		const engine = await h.open(await makeLayout(), { models: [modelSpec(h.recorder, { images: true })] });
		h.recorder.script({ neverEnds: "Looking." }, { text: "Done." });
		engine.send({ ...say("What is this?"), images: [url] });
		await engine.nextOfType("piece");
		engine.send({ type: "retry", images: false });
		engine.send({ type: "stop" });
		expect((await engine.untilSettled()).outcome).toBe("stopped");
		engine.send(say("And now?"));
		expect((await engine.untilSettled()).outcome).toBe("completed");
		expect(h.recorder.chatBodies.map(sees)).toEqual([true, false]);
	}, 90_000);
});
