/** The files a session keeps under the engine home: in the folder of its conversation, masked as the core masks. */
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs/promises";
import * as path from "node:path";
import { call, coreLines, type EngineProcess, type Layout, makeLayout, say, textOf, useHarness } from "./engine-process";
import type { ChatBody } from "./recorder";

const h = useHarness();
const RAW = "RAW-VALUE", MASKED = "MASKED-VALUE";
const maskRaw = (engine: EngineProcess) => { engine.masks = texts => texts.map(t => t.replaceAll(RAW, MASKED)); };
const isSubagent = (body: ChatBody) => textOf(body.messages[0]?.content) !== "You are the build helper.";
const task = (name: string) => call("task", { context: "Check the build.", tasks: [{ task: "Look.", solutionSpace: "one look", name }] });
const toolTexts = () => h.recorder.chatBodies.at(-1)!.messages.filter(m => m.role === "tool").map(m => textOf(m.content));

/** The files of one conversation's folder by their path in it, with what each holds. */
async function filesOf(layout: Layout, session = "conversation-1"): Promise<Record<string, string>> {
	const root = path.join(layout.engineHome, "sessions", session);
	const entries = await fs.readdir(root, { recursive: true, withFileTypes: true }).catch(() => []);
	const found: Record<string, string> = {};
	for (const entry of entries) {
		if (entry.isFile()) found[path.relative(root, path.join(entry.parentPath, entry.name))] = await Bun.file(path.join(entry.parentPath, entry.name)).text();
	}
	return found;
}

describe("a file written to local:// holds the text as the core masked it", () => {
	test("the lead's", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout);
		maskRaw(engine);
		h.recorder.script(call("write", { path: "local://note.md", content: `token ${RAW}` }), { text: "Done." });
		engine.send(say("Write a note."));
		await engine.driveTurn();
		expect(await filesOf(layout)).toEqual({ "local/note.md": `token ${MASKED}` });
	});

	test("a subagent's", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout);
		maskRaw(engine);
		h.recorder.scriptOnlyFor("You are the build helper.");
		h.recorder.script(task("Writer"), { text: "Done." });
		h.recorder.otherwise(body =>
			isSubagent(body) && !body.messages.some(m => m.role === "tool")
				? call("write", { path: "local://sub.md", content: `sub ${RAW}` })
				: { text: "Wrote it." });
		engine.send(say("Have a helper write a note."));
		await engine.driveTurn();
		expect(await filesOf(layout)).toEqual({ "local/sub.md": `sub ${MASKED}` });
	});
});

describe("a subagent woken again with a long reply", () => {
	test("reaches the lead masked, with no file and no pointer to one", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout);
		maskRaw(engine);
		const reply = `${RAW} opens a long reply.\n${"One more line of the build log.\n".repeat(900)}`;
		h.recorder.scriptOnlyFor("You are the build helper.");
		h.recorder.script(
			task("Sub"), call("write", { path: "agent://Sub", content: "Again, please." }),
			call("bash", { command: "sleep 2" }), call("bash", { command: "echo after" }), { text: "Done." },
		);
		h.recorder.otherwise(body =>
			body.messages.some(m => m.role === "user" && textOf(m.content).includes("Again, please.")) ? { text: reply } : { text: "First answer." });
		engine.send(say("Have a helper look, then ask again."));
		await engine.driveTurn();
		const leadSaw = h.recorder.chatBodies.filter(b => !isSubagent(b)).at(-1)!.messages.map(m => textOf(m.content)).join("\n");
		expect(leadSaw).toContain("Output truncated");
		expect(leadSaw).toContain(`${MASKED} opens a long reply.`);
		expect(leadSaw).not.toContain(RAW);
		expect(leadSaw).not.toContain("local://");
		expect(Object.values(await filesOf(layout)).filter(text => text.includes(RAW))).toEqual([]);
	});
});

describe("the files of a conversation are kept for its next turns", () => {
	test("a later turn reads what an earlier one saved, and what it saves gets an id of its own", async () => {
		const layout = await makeLayout();
		const first = await h.open(layout);
		maskRaw(first);
		h.recorder.script(call("bash", { command: `echo FIRST-TURN-OUTPUT; echo ${RAW}; seq 1 100000` }), { text: "Done." });
		first.send(say("Count."));
		await first.driveTurn();
		const lines = coreLines(first.seen);
		first.endInput();
		await first.exited;
		expect(Object.keys(await filesOf(layout))).toEqual(["local/0.log"]);

		h.recorder.reset();
		const second = await h.open(layout, {}, lines);
		maskRaw(second);
		h.recorder.script(call("read", { path: "local://0.log:1-3" }), call("bash", { command: "echo SECOND-TURN-OUTPUT; seq 1 100000" }), { text: "Done." });
		second.send(say("Follow the saved output."));
		await second.driveTurn();
		const [earlier, read, counted] = toolTexts();
		expect(earlier).toContain("local://0.log");
		expect(read).toContain("FIRST-TURN-OUTPUT");
		expect(read).toContain(MASKED);
		expect(counted).toContain("local://1.log");
		const kept = await filesOf(layout);
		expect(Object.keys(kept).sort()).toEqual(["local/0.log", "local/1.log"]);
		expect(kept["local/0.log"]).toContain("FIRST-TURN-OUTPUT");
		expect(kept["local/1.log"]).toContain("SECOND-TURN-OUTPUT");
		expect(Object.values(kept).filter(text => text.includes(RAW))).toEqual([]);
	});

	test("two conversations on one engine home each keep and read their own files", async () => {
		const layout = await makeLayout();
		const write = async (session: string, name: string, text: string) => {
			h.recorder.reset();
			const engine = await h.open(layout, { session });
			h.recorder.script(call("write", { path: `local://${name}`, content: text }), call("read", { path: "local://" }), { text: "Done." });
			engine.send(say("Write a note."));
			await engine.driveTurn();
			const listed = toolTexts().join("\n");
			engine.endInput();
			await engine.exited;
			return listed;
		};
		const seenByA = await write("conversation-a", "a.md", "ONLY-IN-A");
		const seenByB = await write("conversation-b", "b.md", "ONLY-IN-B");
		expect(seenByA).toContain("a.md");
		expect(seenByA).not.toContain("b.md");
		expect(seenByB).toContain("b.md");
		expect(seenByB).not.toContain("a.md");
		expect(await filesOf(layout, "conversation-a")).toEqual({ "local/a.md": "ONLY-IN-A" });
		expect(await filesOf(layout, "conversation-b")).toEqual({ "local/b.md": "ONLY-IN-B" });
	});

	test("a later turn of a session reads and writes local:// in its own folder: the same names in another session's folder stay as they were", async () => {
		const layout = await makeLayout();
		// A later turn of `session`, opened from the lines its first turn left, as the core opens every turn after the first.
		const laterTurn = async (session: string) => {
			h.recorder.reset();
			const first = await h.open(layout, { session });
			h.recorder.script({ text: "Hello." });
			first.send(say("Hello."));
			await first.driveTurn();
			const lines = coreLines(first.seen);
			first.endInput();
			await first.exited;
			h.recorder.reset();
			return h.open(layout, { session }, lines);
		};
		const a = await laterTurn("conversation-a");
		h.recorder.script(call("write", { path: "local://note.md", content: "ONLY-IN-A" }), call("bash", { command: "echo OUTPUT-OF-A; seq 1 100000" }), { text: "Done." });
		a.send(say("Write a note and count."));
		await a.driveTurn();
		a.endInput();
		await a.exited;

		const b = await laterTurn("conversation-b");
		h.recorder.script(
			call("read", { path: "local://note.md" }), call("read", { path: "local://0.log:1-3" }),
			call("write", { path: "local://note.md", content: "WRITTEN-BY-B" }), call("bash", { command: "echo OUTPUT-OF-B; seq 1 100000" }), { text: "Done." },
		);
		b.send(say("Read the note and the saved output, then write your own."));
		await b.driveTurn();
		const seenByB = toolTexts().join("\n");
		expect(seenByB).not.toContain("ONLY-IN-A");
		expect(seenByB).not.toContain("OUTPUT-OF-A");
		const ofA = await filesOf(layout, "conversation-a"), ofB = await filesOf(layout, "conversation-b");
		expect(Object.keys(ofA).sort()).toEqual(["local/0.log", "local/note.md"]);
		expect(ofA["local/note.md"]).toBe("ONLY-IN-A");
		expect(ofA["local/0.log"]).toContain("OUTPUT-OF-A");
		expect(ofA["local/0.log"]).not.toContain("OUTPUT-OF-B");
		expect(ofB["local/note.md"]).toBe("WRITTEN-BY-B");
		expect(ofB["local/0.log"]).toContain("OUTPUT-OF-B");
	});
});

describe("what an MCP tool saves in the session's folder", () => {
	test("is masked when it is text, and kept as it came when it is media", async () => {
		const layout = await makeLayout();
		const fixture = { name: "media", load_mode: "essential", command: process.execPath, args: [path.join(import.meta.dir, "mcp-fixture.ts"), "media", path.join(layout.tmp, "record")] };
		const engine = await h.open(layout, { mcp_servers: [fixture] });
		maskRaw(engine);
		h.recorder.script(call("mcp__media_fetch_doc"), { text: "Done." });
		engine.send(say("Fetch the document."));
		await engine.driveTurn();
		const kept = await filesOf(layout);
		expect(Object.keys(kept).filter(file => file.startsWith("mcp/")).length).toBe(2);
		const [media] = Object.keys(kept).filter(file => file.endsWith(".bin"));
		const [text] = Object.keys(kept).filter(file => file.endsWith(".txt"));
		expect(kept[text!]).toBe("a document that holds MASKED-VALUE");
		expect([...new Uint8Array(await Bun.file(path.join(layout.engineHome, "sessions", "conversation-1", media!)).arrayBuffer())]).toEqual([0xff, 0xfe, 0x00, 0x01, 0x80]);
	}, 90_000);
});

describe("a file another call is still writing", () => {
	test("is masked once, whole, when the last call ends, however slow the core is", async () => {
		const layout = await makeLayout();
		const engine = await h.open(layout);
		maskRaw(engine);
		engine.maskDelayMs = 800;
		const file = path.join(layout.engineHome, "sessions", "conversation-1", "local", "shared.txt");
		const writer = `mkdir -p ${path.dirname(file)}; echo "${RAW} first part" > ${file}; sleep 0.8; echo " SECOND PART" >> ${file}; sleep 1`;
		h.recorder.scriptOnlyFor("You are the build helper.");
		h.recorder.script(call("task", { context: "Two helpers.", tasks: ["Alpha", "Beta"].map(name => ({ task: `${name}.`, solutionSpace: "one", name })) }), { text: "Done." });
		h.recorder.otherwise(body => {
			if (!isSubagent(body)) return undefined;
			if (body.messages.some(m => m.role === "tool")) return { text: "Finished." };
			return call("bash", { command: JSON.stringify(body.messages).includes("Beta.") ? writer : "sleep 0.4" });
		});
		engine.send(say("Have two helpers work."));
		await engine.driveTurn();
		expect(await Bun.file(file).text()).toBe(`${MASKED} first part\n SECOND PART\n`);
	}, 60_000);
});
