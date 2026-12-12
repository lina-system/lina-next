/** Spawns and drives `lina-engine lina` child processes over JSON-line wire frames. */
import { afterAll, afterEach, beforeAll, expect, onTestFinished } from "bun:test";
import * as fs from "node:fs/promises";
import * as os from "node:os";
import * as path from "node:path";
import { readLines } from "@oh-my-pi/pi-utils/stream";
import { type ChatBody, outboundAtRecorder, type Recorder, startRecorder } from "./recorder";

const CLI = path.join(import.meta.dir, "..", "bin.ts");
export type Frame = { type: string } & Record<string, unknown>;
export interface Layout { root: string; home: string; engineHome: string; project: string; tmp: string }

export const HOST_SEARCH = {
	name: "search", load_mode: "essential", description: "Searches the notes.",
	parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
};
export const say = (text: string, when: "now" | "after" = "now", extra: Record<string, unknown> = {}): Frame => ({ type: "say", text, when, ...extra });
export const call = (name: string, args: Record<string, unknown> = {}) => ({ toolCall: { name, arguments: args } });
export const toolResult = (id: unknown, text = "ok", is_error = false): Frame => ({ type: "tool_result", id, text, is_error });

export function coreLines(frames: readonly Frame[], stored: readonly string[] = []): string[] {
	const lines = [...stored];
	for (const f of frames) {
		if (f.type === "line") lines.push(f.line as string);
		else if (f.type === "rewrite") lines.splice(f.from as number, Infinity, ...(f.lines as string[]));
	}
	return lines;
}

export const textOf = (content: unknown): string =>
	Array.isArray(content) ? content.map((p: { text: string }) => p.text).join("") : String(content);
export const userTexts = (bodies: readonly ChatBody[]): string[] =>
	bodies.flatMap(b => b.messages).filter(m => m.role === "user").map(m => textOf(m.content));
export const answerOf = (frames: readonly Frame[]): string =>
	frames.filter(f => f.type === "piece").map(f => f.text).join("");
export const calledIn = (frames: readonly Frame[]): string[] =>
	frames.filter(f => f.type === "line").map(f => JSON.parse(String(f.line))).filter(l => l.message?.role === "assistant")
		.flatMap(l => l.message.content).filter(p => p.type === "toolCall").map(p => p.id);
export const answersOf = (frames: readonly Frame[]) =>
	frames.filter(f => f.type === "line").map(f => JSON.parse(String(f.line))).filter(l => l.type === "message" && l.message?.role === "assistant")
		.map(({ message: m }) => ({
			timestamp: m.timestamp as number,
			text: m.content.filter((p: { type: string }) => p.type === "text").map((p: { text: string }) => p.text).join("\n") as string,
			stopReason: m.stopReason as string,
		}));

export async function makeLayout(): Promise<Layout> {
	const root = await fs.realpath(await fs.mkdtemp(path.join(os.tmpdir(), "lina-frames-")));
	onTestFinished(() => fs.rm(root, { recursive: true, force: true, maxRetries: 3 }));
	const layout = {
		root, home: path.join(root, "home"), engineHome: path.join(root, "engine-home"),
		project: path.join(root, "project"), tmp: path.join(root, "tmp"),
	};
	for (const dir of [layout.home, layout.engineHome, layout.project, layout.tmp]) await fs.mkdir(dir);
	return layout;
}

export const modelSpec = (recorder: Recorder, overrides: Record<string, unknown> = {}): Record<string, unknown> => ({
	id: "recorded-model", api: "openai-completions", base_url: `${recorder.origin}/v1`, api_key: "invented-key",
	context_window: 32000, max_output: 4096, reasoning: false, images: false, ...overrides,
});

/** The core's subagent limits (crates/lina-core/src/talk/subagent.rs). */
export const SUBAGENT_LIMITS = { depth: 1, at_once: 4, answers: 30, turn_requests: 120 };

export const openFrame = (recorder: Recorder, overrides: Record<string, unknown> = {}): Frame => ({
	type: "open", version: 1, system_prompt: "You are the build helper.", tools: [],
	models: [modelSpec(recorder)], model: "recorded-model", effort: "none", session: "conversation-1", mcp_servers: [], result_max: 32_000,
	subagents: SUBAGENT_LIMITS, agents: [], ...overrides,
});

export function useHarness() {
	let recorder: Recorder;
	const started: EngineProcess[] = [];
	beforeAll(async () => { recorder = await startRecorder(); });
	afterAll(async () => { await recorder.close(); });
	afterEach(() => { for (const engine of started.splice(0)) engine.kill(); recorder.reset(); });
	async function start(layout: Layout, env: Record<string, string | undefined> = {}, options?: { preload?: string }): Promise<EngineProcess> {
		const engine = new EngineProcess(layout, recorder, env, options);
		started.push(engine);
		expect(await engine.next()).toEqual({ type: "hello", version: 1 });
		return engine;
	}
	async function open(layout: Layout, overrides: Record<string, unknown> = {}, lines: readonly string[] = []): Promise<EngineProcess> {
		const engine = await start(layout);
		for (const line of lines) engine.send({ type: "line", line });
		engine.send(openFrame(recorder, overrides));
		return engine;
	}
	return { get recorder() { return recorder; }, start, open };
}

export class EngineProcess {
	readonly seen: Frame[] = [];
	masks: ((texts: string[]) => string[]) | undefined = texts => texts;
	/** How long the answer to each `mask` frame is held back, as a slow core would. */
	maskDelayMs = 0;
	readonly #child: Bun.Subprocess<"pipe", "pipe", "pipe">;
	readonly #waiting: Array<() => void> = [];
	#cursor = 0;
	#stderr = "";

	constructor(layout: Layout, recorder: Recorder, env: Record<string, string | undefined> = {}, options: { preload?: string } = {}) {
		const merged: Record<string, string | undefined> = {
			PATH: process.env.PATH, HOME: layout.home, TMPDIR: layout.tmp,
			BUN_INSTALL_CACHE_DIR: path.join(layout.tmp, "bun-install"),
			BUN_RUNTIME_TRANSPILER_CACHE_PATH: path.join(layout.tmp, "bun-transpiler"),
			LINA_ENGINE_HOME: layout.engineHome, ...outboundAtRecorder(recorder), ...env,
		};
		this.#child = Bun.spawn(["bun", ...(options.preload ? ["--preload", options.preload] : []), CLI, "lina"], {
			cwd: layout.project,
			env: Object.fromEntries(Object.entries(merged).filter(([, v]) => v !== undefined)) as Record<string, string>,
			stdin: "pipe", stdout: "pipe", stderr: "pipe",
		});
		void this.#pump(this.#child.stdout);
		void (async () => { for await (const chunk of this.#child.stderr) this.#stderr += new TextDecoder().decode(chunk); })();
	}

	async #pump(stdout: ReadableStream<Uint8Array>): Promise<void> {
		for await (const bytes of readLines(stdout)) {
			const frame = JSON.parse(new TextDecoder().decode(bytes)) as Frame;
			this.seen.push(frame);
			if (frame.type === "mask" && this.masks) {
				const answer = { type: "masked", id: frame.id, texts: this.masks(frame.texts as string[]) };
				if (this.maskDelayMs > 0) setTimeout(() => this.send(answer), this.maskDelayMs); else this.send(answer);
			}
			for (const wake of this.#waiting.splice(0)) wake();
		}
		for (const wake of this.#waiting.splice(0)) wake();
	}

	get stderr(): string { return this.#stderr; }
	get pid(): number { return this.#child.pid; }
	get exited(): Promise<number> { return this.#child.exited; }
	framesOf(type: string): Frame[] { return this.seen.filter(f => f.type === type); }
	sendLine(line: string): void { this.#child.stdin.write(`${line}\n`); this.#child.stdin.flush(); }
	send(frame: Frame): void { this.sendLine(JSON.stringify(frame)); }
	endInput(): void { this.#child.stdin.end(); }
	kill(): void { this.#child.kill(); }

	async next(timeoutMs = 60_000): Promise<Frame> {
		const deadline = Date.now() + timeoutMs;
		while (this.#cursor >= this.seen.length) {
			const left = deadline - Date.now();
			if (left <= 0) throw new Error(`no frame in ${timeoutMs} ms; seen ${JSON.stringify(this.seen)}\nstderr: ${this.#stderr}`);
			const woke = Promise.withResolvers<void>();
			this.#waiting.push(woke.resolve);
			await Promise.race([woke.promise, Bun.sleep(left)]);
		}
		return this.seen[this.#cursor++]!;
	}

	async nextOfType(type: string, timeoutMs = 60_000): Promise<Frame> {
		for (;;) {
			const frame = await this.next(timeoutMs);
			if (frame.type === type) return frame;
		}
	}

	async untilSettled(timeoutMs = 60_000): Promise<Frame> { return this.nextOfType("settled", timeoutMs); }

	async driveTurn(opts?: { onAsk?: (f: Frame) => Frame; onCall?: (f: Frame) => Frame | undefined }) {
		const asked: Frame[] = [];
		const calls: Frame[] = [];
		for (;;) {
			const frame = await this.next();
			if (frame.type === "settled") return { settled: frame, asked, calls };
			if (frame.type === "ask") {
				asked.push(frame);
				this.send(opts?.onAsk ? opts.onAsk(frame) : { type: "verdict", id: frame.id, verdict: "allow" });
			} else if (frame.type === "tool_call") {
				calls.push(frame);
				const reply = opts?.onCall?.(frame);
				if (reply) this.send(reply);
			}
		}
	}
}
