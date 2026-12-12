/** Host tools and core approval/redaction extensions over wire frames. */
import type { Dirent } from "node:fs";
import * as fs from "node:fs/promises";
import * as path from "node:path";
import type { TSchema } from "@oh-my-pi/pi-ai";
import { normalizeSchemaForMCP } from "@oh-my-pi/pi-ai/utils/schema";
import { isEnoent, prompt } from "@oh-my-pi/pi-utils";
import type { CustomTool } from "../packages/coding-agent/src/extensibility/custom-tools/types";
import type { ExtensionFactory } from "../packages/coding-agent/src/extensibility/extensions/types";
import type { BashToolResultEvent } from "../packages/coding-agent/src/extensibility/shared-events";
import { resolveLocalRoot } from "../packages/coding-agent/src/internal-urls/local-root";
import { AgentRegistry } from "../packages/coding-agent/src/registry/agent-registry";
import { isAgentViewSession } from "../packages/coding-agent/src/session/agent-session-handle";
import { resolveToolTier } from "../packages/coding-agent/src/tools/approval";
import { isReadableUrlPath, type ReadToolDetails } from "../packages/coding-agent/src/tools/details/read";
import { kReadOriginals, type WithReadOriginals } from "../packages/coding-agent/src/tools/details/read-originals";
import { readDetailsLinkPath } from "../packages/coding-agent/src/tools/read";
import { earlierCalls, OBSERVED_BY } from "../packages/coding-agent/src/tools/earlier-calls";
import type { SearchGate, SearchGateRequest } from "../packages/coding-agent/src/tools/search-gate";
import { TOOL_TIMEOUTS } from "../packages/coding-agent/src/tools/tool-timeouts";
import { isToolSearch } from "./tool-search";
import { type EngineFrame, type HostToolSpec, type MaskedFrame, type MaskQuote, sendFrame, type ToolResultFrame, type VerdictFrame } from "./frames";
import { kMcpOriginal, type WithMcpOriginal } from "./mcp";
import type { SubagentGate } from "./subagents";
import pastTheLimit from "./past-the-limit.md" with { type: "text" };
import scratchOnly from "./scratch-only.md" with { type: "text" };
import searchLeftOut from "./search-left-out.md" with { type: "text" };
import subagentDepth from "./subagent-depth.md" with { type: "text" };
import taskTurnSpent from "./task-turn-spent.md" with { type: "text" };

export class Replies<T> {
	readonly #waiting = new Map<string, PromiseWithResolvers<T>>();
	readonly #prefix: string;
	#count = 0;
	constructor(prefix: string) { this.#prefix = prefix; }

	async request(build: (id: string) => EngineFrame, signal?: AbortSignal): Promise<T> {
		signal?.throwIfAborted();
		const id = `${this.#prefix}${++this.#count}`, waiting = Promise.withResolvers<T>();
		this.#waiting.set(id, waiting);
		const onAbort = () => waiting.reject(signal?.reason);
		signal?.addEventListener("abort", onAbort, { once: true });
		try { sendFrame(build(id)); return await waiting.promise; } finally { signal?.removeEventListener("abort", onAbort); this.#waiting.delete(id); }
	}
	deliver(id: string, reply: T): void { this.#waiting.get(id)?.resolve(reply); }
	cancelAll(reason: Error): void { for (const waiting of this.#waiting.values()) waiting.reject(reason); }
}

/** The core's tools; a subagent's calls of them are marked, so the core holds them to what a subagent may use. */
export function createHostTools(specs: readonly HostToolSpec[], results: Replies<ToolResultFrame>, subagent?: true): CustomTool[] {
	return specs.map(spec => ({
		name: spec.name, label: spec.name, description: spec.description,
		parameters: normalizeSchemaForMCP(spec.parameters) as TSchema,
		approval: "read", strict: false, refuseUnknownArgs: true, loadMode: spec.load_mode,
		async execute(toolCallId, params, _onUpdate, ctx, signal) {
			await earlierCalls(ctx, signal, OBSERVED_BY.read);
			const result = await results.request(id => ({
				type: "tool_call", id, call: toolCallId, tool: spec.name, arguments: params as unknown as Record<string, unknown>, ...(subagent && { subagent }),
			}), signal);
			return { content: [{ type: "text", text: result.text }, ...(result.note === undefined ? [] : [{ type: "text" as const, text: result.note }])], isError: result.is_error };
		},
	}));
}

const LOCAL = "local://";

/** The file a `local://` target names, which the core's read rules can judge; any other target, or one that leaves the root, as given. */
function localFile(root: string, target: string): string {
	if (!target.startsWith(LOCAL)) return target;
	const file = path.resolve(root, target.slice(LOCAL.length));
	return file.startsWith(root + path.sep) ? file : target;
}

export function createAskExtension(hostToolNames: ReadonlySet<string>, verdicts: Replies<VerdictFrame>, gate: SubagentGate): ExtensionFactory {
	return pi => {
		// A subagent and the session can carry the same call id, so a call is keyed by its agent as well.
		const key = (agent: string, call: string) => `${agent}\0${call}`;
		// The core's note on an allowed call follows that call's result.
		const notes = new Map<string, string>();
		pi.on("tool_result", (event, ctx) => {
			const k = key(ctx.agent.id, event.toolCallId), note = notes.get(k);
			if (note === undefined) return undefined;
			notes.delete(k);
			return { content: [...event.content, { type: "text", text: note }] };
		});
		// A call that fails before its `tool_call` hook (an unknown tool, arguments its schema refuses) asks the core
		// nothing, so its end is told to the core, which counts it as it counts the others (docs/core/engine.md).
		const hooked = new Set<string>(), unasked = new Map<string, unknown>();
		pi.on("tool_execution_start", (event, ctx) => {
			const k = key(ctx.agent.id, event.toolCallId);
			if (!hooked.has(k)) unasked.set(k, event.args);
		});
		pi.on("tool_execution_end", (event, ctx) => {
			const k = key(ctx.agent.id, event.toolCallId), args = unasked.get(k);
			hooked.delete(k);
			if (!unasked.delete(k)) return;
			// A subagent's next request waits for the core to count this call (lina#844).
			const subagent = ctx.agent.kind === "sub" && { subagent: true as const, id: gate.told(ctx.agent.id) };
			sendFrame({ type: "unasked", call: event.toolCallId, tool: event.toolName, arguments: args, ...subagent });
		});
		pi.on("tool_call", async (event, ctx) => {
			hooked.add(key(ctx.agent.id, event.toolCallId));
			// A host tool call of the session itself only runs on the core; a subagent's is asked first, as all its calls are.
			const subagent = ctx.agent.kind === "sub";
			if (hostToolNames.has(event.toolName) && !subagent) return undefined;
			const session = AgentRegistry.global().get(ctx.agent.id)?.session;
			const tool = session && isAgentViewSession(session) ? session.getToolByName(event.toolName) : undefined;
			if (!tool) throw new Error(`no tool ${event.toolName} in the session of ${ctx.agent.id}`);
			const input = event.input as unknown as Record<string, unknown>;
			const root = resolveLocalRoot(ctx.sessionManager);
			const targets = (tool.approvalCacheTargets?.(input) ?? []).filter(t => t.length > 0).map(t => (tool.name === "read" ? localFile(root, t) : t));
			// Public URL reads report no approvalCacheTargets locally, so forward the URL for core policy.
			if (targets.length === 0 && tool.name === "read" && typeof input.path === "string" && isReadableUrlPath(input.path)) targets.push(input.path);
			const server = (tool as { mcpServerName?: unknown }).mcpServerName;
			const answer = await verdicts.request(id => ({
				type: "ask", id, call: event.toolCallId, tool: event.toolName, arguments: input, tier: resolveToolTier(tool, input),
				...((targets.length > 0 || isToolSearch(tool)) && { targets }), ...(typeof server === "string" && { server }), ...(subagent && { subagent }),
			}));
			if (answer.verdict === "allow" && answer.note !== undefined) notes.set(key(ctx.agent.id, event.toolCallId), answer.note);
			return answer.verdict === "allow" ? undefined : { block: true, reason: answer.reason ?? "The core did not allow this tool call." };
		});
	};
}

/** Refuses the session's `task` calls once the subagents of the turn have made all the requests they may. */
export function createTurnBudgetExtension(spent: () => boolean, turnRequests: number): ExtensionFactory {
	const reason = prompt.render(taskTurnSpent, { turnRequests }).trim();
	return pi => {
		pi.on("tool_call", (event, ctx) => (event.toolName === "task" && ctx.agent.kind === "main" && spent() ? { block: true, reason } : undefined));
	};
}

/** Refuses a `task` call of a subagent at the core's depth. After the ask extension, so the core answers the ask first. */
export function createDepthExtension(depth: number): ExtensionFactory {
	const reason = prompt.render(subagentDepth, { depth }).trim();
	return pi => {
		pi.on("tool_call", (event, ctx) => (event.toolName === "task" && ctx.agent.kind === "sub" && ctx.agent.depth >= depth ? { block: true, reason } : undefined));
	};
}

export function createSearchGate(verdicts: Replies<VerdictFrame>, searched: Map<string, Set<string>>): SearchGate {
	const blocked = async (request: SearchGateRequest, files: readonly string[]): Promise<string[]> => {
		const answer = await verdicts.request(id => ({ type: "ask", id, call: request.call, tool: request.tool, arguments: request.input as Record<string, unknown>, tier: "read", targets: [...files], search: true }));
		if (answer.verdict === "allow") return [];
		if (files.length === 1) return [...files];
		const half = files.length >> 1;
		return (await Promise.all([blocked(request, files.slice(0, half)), blocked(request, files.slice(half))])).flat();
	};
	return async request => {
		const refused = new Set(await blocked(request, [...request.files.keys()]));
		const shown = searched.get(request.call) ?? new Set<string>();
		for (const file of request.files.keys()) if (!refused.has(file)) shown.add(file);
		searched.set(request.call, shown);
		if (refused.size === 0) return { refused };
		let matches = 0;
		for (const file of refused) matches += request.files.get(file) ?? 0;
		return { refused, note: prompt.render(searchLeftOut, { matches, files: refused.size }).trim() };
	};
}

// Shorter than the 30s tool_result handler timeout so unredacted results are suppressed instead of leaked.
const MASK_WAIT_MS = 20_000, SAVED_MAX_BYTES = 24 << 20;
const NOT_MASKED = "The result of this call is not shown: the core did not redact it.";
const NOT_SAVED = "This output is not kept: the core did not redact it.\n";

export async function maskText(masks: Replies<MaskedFrame>, text: string, wait: AbortSignal = AbortSignal.timeout(MASK_WAIT_MS)): Promise<string> {
	const answer = await masks.request(id => ({ type: "mask", id, texts: [text] }), wait);
	if (answer.texts.length !== 1) throw new Error("masked does not answer the text");
	return answer.texts[0]!;
}

/** The files under a session's folder with the size and change time each had, so a later look finds what a call wrote. */
async function sessionFiles(root: string): Promise<Map<string, string>> {
	const found = new Map<string, string>();
	let entries: Dirent[];
	try { entries = await fs.readdir(root, { recursive: true, withFileTypes: true }); } catch (error) { if (isEnoent(error)) return found; throw error; }
	for (const entry of entries) {
		if (!entry.isFile()) continue;
		const file = path.join(entry.parentPath, entry.name);
		try { const stat = await Bun.file(file).stat(); found.set(file, `${stat.mtimeMs}:${stat.size}`); } catch (error) { if (!isEnoent(error)) throw error; }
	}
	return found;
}

/**
 * Masks the text files a tool call wrote anywhere in the session's folder, whichever tool or command wrote them. A file
 * that is not text (media a tool saved) cannot be masked and stays as it came.
 */
async function maskWritten(files: readonly string[], masks: Replies<MaskedFrame>, done: Map<string, number>): Promise<void> {
	const wait = AbortSignal.timeout(MASK_WAIT_MS);
	for (const file of files) {
		let text: string, bytesLen: number;
		try {
			const stat = await Bun.file(file).stat();
			if (done.get(file) === stat.mtimeMs) continue;
			const bytes = await Bun.file(file).bytes();
			bytesLen = bytes.length;
			text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
		} catch { continue; }
		let masked = NOT_SAVED;
		if (bytesLen <= SAVED_MAX_BYTES) {
			try { masked = await maskText(masks, text, wait); } catch {}
		}
		if (masked !== text) await Bun.write(file, masked);
		done.set(file, (await Bun.file(file).stat()).mtimeMs);
	}
}

/** The files a result came from, which the core reads to mask it by what they hold: a read's file, a search's files. */
function sourceFiles(event: { toolName: string; toolCallId: string; details?: unknown }, searched: Map<string, Set<string>>): string[] {
	const files = [...(searched.get(event.toolCallId) ?? [])];
	searched.delete(event.toolCallId);
	const read = event.toolName === "read" ? readDetailsLinkPath(event.details as ReadToolDetails | undefined) : null;
	if (read !== null && path.isAbsolute(read)) files.push(read);
	return files;
}

/**
 * Every writer in the session's folder is a tool call of the session or of one of its subagents, which share the folder.
 * The folder is rewritten only while none runs, since a rewrite would drop what a running call appends meanwhile. A
 * `task` call writes nothing itself and runs for its subagents' whole run, whose own calls are counted, so it is not.
 * A call is keyed by its agent as well as its id: a subagent and the session can carry the same call id.
 */
class Writers {
	readonly #running = new Set<string>();
	#listing: Promise<Map<string, string>> | undefined;
	#folder = "";
	#masking: Promise<void> | undefined;
	readonly #masks: Replies<MaskedFrame>;
	readonly #done = new Map<string, number>();

	constructor(masks: Replies<MaskedFrame>) { this.#masks = masks; }

	/** Registers a call that may write, after any masking pass in progress, and returns once the listing it is judged by exists. */
	async begin(agent: string, call: string, folder: string): Promise<void> {
		while (this.#masking) await this.#masking;
		this.#running.add(`${agent}\0${call}`);
		this.#listing ??= (this.#folder = folder, sessionFiles(folder));
		await this.#listing;
	}

	/** Ends one call, or every call of an agent when `call` is undefined. The last call to end masks what changed since the quiet folder was listed. */
	end(agent: string, call?: string): Promise<void> {
		const before = this.#running.size;
		for (const key of this.#running) if (call === undefined ? key.startsWith(`${agent}\0`) : key === `${agent}\0${call}`) this.#running.delete(key);
		if (this.#running.size > 0 || before === this.#running.size) return Promise.resolve();
		const listing = this.#listing!, folder = this.#folder;
		this.#listing = undefined;
		return this.#masking = (async () => {
			try {
				const earlier = await listing;
				const written = [...(await sessionFiles(folder))].filter(([file, seen]) => earlier.get(file) !== seen).map(([file]) => file);
				await maskWritten(written, this.#masks, this.#done);
			} finally { this.#masking = undefined; }
		})();
	}
}

export function createMaskExtension(hostToolNames: ReadonlySet<string>, masks: Replies<MaskedFrame>, given: boolean, searched: Map<string, Set<string>>): ExtensionFactory {
	const writers = new Writers(masks);
	return pi => {
		pi.on("tool_call", async (event, ctx) => {
			const folder = ctx.sessionManager.getArtifactsDir();
			if (!hostToolNames.has(event.toolName) && event.toolName !== "task" && folder !== null) await writers.begin(ctx.agent.id, event.toolCallId, folder);
			return undefined;
		});
		// A call a later gate stops after it began has no result, and a loop that ends leaves none running.
		pi.on("tool_execution_end", (event, ctx) => writers.end(ctx.agent.id, event.toolCallId));
		pi.on("agent_end", (_event, ctx) => writers.end(ctx.agent.id));
		pi.on("tool_result", async (event, ctx) => {
			if (hostToolNames.has(event.toolName)) return undefined;
			const files = sourceFiles(event, searched);
			const saved = writers.end(ctx.agent.id, event.toolCallId);
			const texts = event.content.flatMap(part => (part.type === "text" ? [part.text] : []));
			if (texts.length === 0) { await saved; return undefined; }
			const details = event.toolName === "bash" || given ? event.details : undefined;
			const sent = [...texts, ...(details === undefined ? [] : strings(details))];
			const source = outsideSource(event.toolName, event.details);
			const quote: MaskQuote | undefined = source === undefined ? undefined : { source, count: texts.length };
			try {
				const [answer] = await Promise.all([masks.request(id => ({ type: "mask", id, texts: sent, ...(quote && { quote }), ...(files.length > 0 && { files }) }), AbortSignal.timeout(MASK_WAIT_MS)), saved]);
				if (answer.texts.length !== sent.length) throw new Error("masked does not answer every text");
				let next = 0;
				const masked = () => answer.texts[next++]!;
				return {
					content: event.content.map(part => (part.type === "text" ? { ...part, text: masked() } : part)),
					...(details !== undefined && { details: withStrings(details, masked) }),
				};
			} catch { return { content: [{ type: "text", text: NOT_MASKED }], ...(details !== undefined && { details: {} }), isError: true }; }
		});
	};
}

/** Where a tool's answer came from when it is outside text: a web page, a search result, or another tool's answer. */
function outsideSource(toolName: string, details: unknown): string | undefined {
	if (toolName === "web_search") return toolName;
	const d = details as (WithReadOriginals & WithMcpOriginal) | undefined;
	return d?.[kMcpOriginal]?.source ?? d?.[kReadOriginals]?.find(o => o.kind !== "file")?.source;
}

function strings(value: unknown, found: string[] = []): string[] {
	if (typeof value === "string") found.push(value);
	else if (Array.isArray(value)) for (const item of value) strings(item, found);
	else if (value !== null && typeof value === "object") for (const item of Object.values(value)) strings(item, found);
	return found;
}

function withStrings(value: unknown, next: () => string): unknown {
	if (typeof value === "string") return next();
	if (Array.isArray(value)) return value.map(item => withStrings(item, next));
	if (value !== null && typeof value === "object") {
		const replaced: Record<string | symbol, unknown> = Object.fromEntries(Object.entries(value).map(([k, item]) => [k, withStrings(item, next)]));
		for (const sym of Object.getOwnPropertySymbols(value)) replaced[sym] = (value as Record<symbol, unknown>)[sym];
		return replaced;
	}
	return value;
}

const PAST_THE_LIMIT = pastTheLimit.trim(), SCRATCH_ONLY = scratchOnly.trim();

export function limitedTimeout(asked: unknown, limit: number): number | undefined {
	if (asked === undefined) return TOOL_TIMEOUTS.bash.default > limit ? limit : undefined;
	return typeof asked === "number" && (asked === 0 || asked > limit) ? limit : undefined;
}

export function createToolLimitExtension(limit: number): ExtensionFactory {
	return pi => {
		if (limit === 0) return;
		pi.on("tool_call", event => {
			if (event.toolName !== "bash") return undefined;
			const timeout = limitedTimeout(event.input.timeout, limit);
			return timeout === undefined ? undefined : { input: { ...event.input, timeout } };
		});
		pi.on("tool_result", event => {
			if (event.toolName !== "bash") return undefined;
			const { details } = event as BashToolResultEvent;
			return details?.timedOut && details.timeoutSeconds === limit ? { content: [...event.content, { type: "text", text: PAST_THE_LIMIT }] } : undefined;
		});
	};
}

export function createScratchNoteExtension(): ExtensionFactory {
	return pi => {
		if (!process.env.LINA_WRITE_ROOT) return;
		pi.on("tool_result", event => {
			if (event.toolName !== "bash") return undefined;
			return event.content.some(p => p.type === "text" && p.text.includes("Permission denied"))
				? { content: [...event.content, { type: "text", text: SCRATCH_ONLY }] } : undefined;
		});
	};
}
