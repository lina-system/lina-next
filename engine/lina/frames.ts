/** Wire protocol framing between core and engine (docs/core/engine.md). */
import * as fs from "node:fs";
import type { ToolLoadMode, ToolTier } from "@oh-my-pi/pi-agent-core";
import type { ImageContent } from "@oh-my-pi/pi-ai";

export const PROTOCOL_VERSION = 1;
export const TOOL_SEARCH = "tool_search";
export type ErrorName = "version" | "malformed" | "unknown_frame" | "failed";

export class FrameError extends Error {
	constructor(readonly errorName: ErrorName, message: string) {
		super(message);
	}
}

export interface HostToolSpec { name: string; description: string; parameters: Record<string, unknown>; load_mode: ToolLoadMode }
export interface ModelSpec { id: string; api: string; base_url: string; api_key?: string; context_window: number; max_output: number; reasoning: boolean; images: boolean }

export const EFFORTS = ["none", "minimal", "low", "medium", "high", "xhigh", "max"] as const;
export type Effort = (typeof EFFORTS)[number];

export type McpServerSpec = { name: string; timeout_ms?: number; load_mode: ToolLoadMode; tool_modes?: Record<string, ToolLoadMode> } & (
	| { command: string; args?: string[]; env?: Record<string, string> }
	| { url: string; headers?: Record<string, string> }
);

/** The core's limits on the subagents of one turn: how deep they nest, how many run at once, and how many model requests one and all may make. */
export interface SubagentLimits { depth: number; at_once: number; answers: number; turn_requests: number }
/** An agent the core gives for `task` to offer: its prompt is the role text of the subagent's block. */
export interface AgentSpec { name: string; description: string; prompt: string }

export interface OpenFrame {
	type: "open"; version: number; system_prompt: string; tools: HostToolSpec[]; models: ModelSpec[];
	model: string; effort: Effort; session: string; mcp_servers: McpServerSpec[]; tool_limit: number; result_max: number;
	env: Record<string, string>; ended_lines: number; subagents: SubagentLimits; agents: AgentSpec[];
}

export interface SayFrame { type: "say"; text: string; when: "now" | "after"; notes?: string; images?: ImageContent[]; may_end_empty?: boolean }
export interface RetryFrame { type: "retry"; images?: false; may_end_empty?: boolean }
export interface ToolResultFrame { type: "tool_result"; id: string; text: string; is_error: boolean; note?: string }
export interface VerdictFrame { type: "verdict"; id: string; verdict: "allow" | "block"; reason?: string; note?: string }
export interface MaskedFrame { type: "masked"; id: string; texts: string[] }
/** The core counted the call of the `unasked` frame `id` (lina#844). */
export interface CountedFrame { type: "counted"; id: string }

export type CoreFrame =
	| { type: "line"; line: string } | OpenFrame | SayFrame | { type: "stop" } | RetryFrame | { type: "hold" }
	| ToolResultFrame | VerdictFrame | MaskedFrame | CountedFrame;

/** `search` asks about the files a running search found, not about a call: the core does not count it as a call. */
export interface AskFrame { type: "ask"; id: string; call: string; tool: string; arguments: Record<string, unknown>; tier: ToolTier; targets?: string[]; server?: string; subagent?: true; search?: true }
export interface SettledError { message: string; status?: number; retry_after_ms?: number; model_call?: false; images?: true }

/** The first `count` texts of a mask are outside text from `source`, which the core returns quoted (lina#575). */
export interface MaskQuote { source: string; count: number }

export type ReadFrame = { type: "read"; tool: string; call: string; kind: "file" | "web_page" | "tool_result"; source: string }
	& ({ text: string } | { sha256: string; bytes: number });

export type EngineFrame =
	| { type: "hello"; version: number }
	| { type: "line"; line: string }
	| { type: "rewrite"; from: number; lines: string[]; size: number }
	| { type: "tool_call"; id: string; call: string; tool: string; arguments: Record<string, unknown>; subagent?: true }
	| AskFrame
	/** A subagent's carries `id`, which the core's `counted` returns. */
	| { type: "unasked"; call: string; tool: string; arguments: unknown; subagent?: true; id?: string }
	| { type: "mask"; id: string; texts: string[]; quote?: MaskQuote; files?: string[] }
	| { type: "piece"; answer: string; text: string }
	| { type: "usage"; model: string; input: number; output: number; cache_read: number; cache_write: number; cost?: number; started_at: number; duration_ms: number; first_token_ms?: number; failed: boolean; subagent?: true }
	| ReadFrame
	| { type: "held" }
	| { type: "settled"; says: number; outcome: "completed" | "stopped" | "failed"; error?: SettledError }
	| { type: "error"; name: ErrorName; message: string };

type JsonObject = Record<string, unknown>;
type Guard<T> = (v: unknown) => v is T;

const isObject = (v: unknown): v is JsonObject => typeof v === "object" && v !== null && !Array.isArray(v);
const isString = (v: unknown): v is string => typeof v === "string";
const isNumber = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);
const isBool = (v: unknown): v is boolean => typeof v === "boolean";
const isStringList = (v: unknown): v is string[] => Array.isArray(v) && v.every(isString);
const isStringMap = (v: unknown): v is Record<string, string> => isObject(v) && Object.values(v).every(isString);
const isObjList = (v: unknown): v is JsonObject[] => Array.isArray(v) && v.every(isObject);
/** The session names a folder under the engine home, so nothing in it may lead out of that folder. */
const isFolderName = (v: unknown): v is string => typeof v === "string" && /^[A-Za-z0-9][A-Za-z0-9-]*$/.test(v);
const isDuration = (v: unknown): v is number => isNumber(v) && v > 0;
const malformed = (type: string, problem: string): FrameError => new FrameError("malformed", `frame "${type}": ${problem}`);

function req<T>(frame: JsonObject, key: string, check: Guard<T>, label: string, prefix = ""): T {
	const value = frame[key];
	if (!check(value)) throw malformed(String(frame.type), `${prefix}"${key}" must be ${label}`);
	return value;
}
const opt = <T>(frame: JsonObject, key: string, check: Guard<T>, label: string, prefix = ""): T | undefined =>
	frame[key] === undefined ? undefined : req(frame, key, check, label, prefix);
const str = (f: JsonObject, k: string) => req(f, k, isString, "a string");
const num = (f: JsonObject, k: string) => req(f, k, isNumber, "a number");
const bool = (f: JsonObject, k: string) => req(f, k, isBool, "a boolean");

function wholeOrZero(open: JsonObject, key: string, unit: string): number {
	const value = opt(open, key, isNumber, "a number");
	if (value === undefined) return 0;
	if (!Number.isInteger(value) || value < 0) throw malformed("open", `"${key}" must be ${unit}`);
	return value;
}

function resultMax(open: JsonObject): number {
	const value = num(open, "result_max");
	if (!Number.isInteger(value) || value < 1) throw malformed("open", `"result_max" must be a whole number of bytes above 0`);
	return value;
}

function parseSubagents(open: JsonObject): SubagentLimits {
	const limits = req(open, "subagents", isObject, "an object");
	const count = (key: keyof SubagentLimits): number => {
		const value = limits[key];
		if (!isNumber(value) || !Number.isInteger(value) || value < 1) throw malformed("open", `in "subagents", "${key}" must be a whole number above 0`);
		return value;
	};
	return { depth: count("depth"), at_once: count("at_once"), answers: count("answers"), turn_requests: count("turn_requests") };
}

function parseAgents(open: JsonObject): AgentSpec[] {
	const names = new Set<string>();
	return req(open, "agents", isObjList, "a list of objects").map(entry => {
		const f = { ...entry, type: "open" }, p = 'in "agents", ';
		const name = req(f, "name", isString, "a string", p);
		if (names.has(name)) throw malformed("open", `two agents are named "${name}"`);
		names.add(name);
		return { name, description: req(f, "description", isString, "a string", p), prompt: req(f, "prompt", isString, "a string", p) };
	});
}

function imagesField(frame: JsonObject): ImageContent[] | undefined {
	if (frame.images === undefined) return undefined;
	if (!Array.isArray(frame.images)) throw malformed(String(frame.type), `"images" must be a list`);
	return frame.images.map(url => {
		const match = typeof url === "string" ? /^data:([^;,]+);base64,/.exec(url) : null;
		if (!match) throw malformed(String(frame.type), `each of "images" is a base64 data URL`);
		return { type: "image", mimeType: match[1], data: (url as string).slice(match[0].length) };
	});
}

const isLoadMode = (v: unknown): v is ToolLoadMode => v === "essential" || v === "discoverable";
const isToolModes = (v: unknown): v is Record<string, ToolLoadMode> => isObject(v) && Object.values(v).every(isLoadMode);
const loadMode = (entry: JsonObject) => req(entry, "load_mode", isLoadMode, '"essential" or "discoverable"');

function parseMcpServers(open: JsonObject): McpServerSpec[] {
	const names = new Set<string>();
	const p = 'in "mcp_servers", ';
	return req(open, "mcp_servers", isObjList, "a list of objects").map(entry => {
		const f = { ...entry, type: "open" };
		const name = req(f, "name", isString, "a string", p);
		if (names.has(name)) throw malformed("open", `two MCP servers are named "${name}"`);
		names.add(name);
		if ((entry.command === undefined) === (entry.url === undefined)) throw malformed("open", `an MCP server has exactly one of "command" and "url"`);
		// 0 would allow a hanging server to stall session open indefinitely.
		const timeout_ms = opt(f, "timeout_ms", isDuration, "a positive number", p);
		const transport = entry.url !== undefined
			? { url: req(f, "url", isString, "a string", p), headers: opt(f, "headers", isStringMap, "an object of strings", p) }
			: { command: req(f, "command", isString, "a string", p), args: opt(f, "args", isStringList, "a list of strings", p), env: opt(f, "env", isStringMap, "an object of strings", p) };
		return { name, ...transport, timeout_ms, load_mode: loadMode(f), tool_modes: opt(f, "tool_modes", isToolModes, "an object of load modes", p) };
	});
}

function parseOpen(frame: JsonObject): OpenFrame {
	const version = num(frame, "version");
	if (version !== PROTOCOL_VERSION) throw new FrameError("version", `the engine speaks version ${PROTOCOL_VERSION}, open carries ${version}`);
	const tools = req(frame, "tools", isObjList, "a list of objects").map(t => {
		if (!isObject(t.parameters)) throw malformed("open", `tool "parameters" must be an object`);
		const f = { ...t, type: "open" };
		const name = str(f, "name");
		if (name === TOOL_SEARCH) throw malformed("open", `${TOOL_SEARCH} is reserved for the session catalog`);
		return { name, description: str(f, "description"), parameters: t.parameters, load_mode: loadMode(f) };
	});
	const models = req(frame, "models", isObjList, "a list of objects").map(m => {
		const f = { ...m, type: "open" };
		return {
			id: str(f, "id"), api: str(f, "api"), base_url: str(f, "base_url"), api_key: opt(f, "api_key", isString, "a string"),
			context_window: num(f, "context_window"), max_output: num(f, "max_output"), reasoning: bool(f, "reasoning"), images: bool(f, "images"),
		};
	});
	const effort = str(frame, "effort");
	if (!(EFFORTS as readonly string[]).includes(effort)) throw malformed("open", `"effort" is one of ${EFFORTS.join(", ")}`);
	return {
		type: "open", version, system_prompt: str(frame, "system_prompt"), tools, models,
		model: str(frame, "model"), effort: effort as Effort, session: req(frame, "session", isFolderName, "a name of letters, digits and hyphens that starts with a letter or digit"),
		mcp_servers: parseMcpServers(frame), tool_limit: wholeOrZero(frame, "tool_limit", "a whole number of seconds"), result_max: resultMax(frame),
		env: { ...opt(frame, "env", isStringMap, "an object of strings") }, ended_lines: wholeOrZero(frame, "ended_lines", "a whole number"),
		subagents: parseSubagents(frame), agents: parseAgents(frame),
	};
}

/** Decodes one stdin line. Throws {@link FrameError} named `malformed`, `version`, or `unknown_frame`. */
export function parseCoreFrame(line: string): CoreFrame {
	let frame: unknown;
	try { frame = JSON.parse(line); } catch { throw new FrameError("malformed", "the line is not JSON"); }
	if (!isObject(frame) || typeof frame.type !== "string") throw new FrameError("malformed", "a frame is a JSON object with a string type");
	switch (frame.type) {
		case "line": return { type: "line", line: str(frame, "line") };
		case "open": return parseOpen(frame);
		case "say": {
			const when = str(frame, "when");
			if (when !== "now" && when !== "after") throw malformed("say", `"when" is "now" or "after"`);
			return { type: "say", text: str(frame, "text"), when, notes: opt(frame, "notes", isString, "a string"), images: imagesField(frame), may_end_empty: opt(frame, "may_end_empty", isBool, "a boolean") };
		}
		case "stop": case "hold": return { type: frame.type };
		case "retry": {
			if (frame.images !== undefined && frame.images !== false) throw malformed("retry", `"images" is false when present`);
			const may_end_empty = opt(frame, "may_end_empty", isBool, "a boolean");
			return { type: "retry", ...(frame.images === false && { images: false as const }), ...(may_end_empty !== undefined && { may_end_empty }) };
		}
		case "tool_result": return { type: "tool_result", id: str(frame, "id"), text: str(frame, "text"), is_error: bool(frame, "is_error"), note: opt(frame, "note", isString, "a string") };
		case "verdict": {
			const verdict = str(frame, "verdict");
			if (verdict !== "allow" && verdict !== "block") throw malformed("verdict", `"verdict" is "allow" or "block"`);
			return { type: "verdict", id: str(frame, "id"), verdict, reason: opt(frame, "reason", isString, "a string"), note: opt(frame, "note", isString, "a string") };
		}
		case "masked": return { type: "masked", id: str(frame, "id"), texts: req(frame, "texts", isStringList, "a list of strings") };
		case "counted": return { type: "counted", id: str(frame, "id") };
		default: throw new FrameError("unknown_frame", `no frame is named "${frame.type}"`);
	}
}

export const nonNegativeMs = (ms: number): number => (Number.isFinite(ms) ? Math.max(0, Math.round(ms)) : 0);
export const retryAfterMs = (ms: number): number => (Number.isFinite(ms) ? Math.max(0, Math.ceil(ms)) : 0);

let frameFd = 1;
export function sendFramesTo(fd: number): void { frameFd = fd; }

/** Blocking write so `line` frames reach the pipe before execution continues. */
export function sendFrame(frame: EngineFrame): void {
	const bytes = Buffer.from(`${JSON.stringify(frame)}\n`, "utf8");
	let written = 0;
	while (written < bytes.length) {
		try { written += fs.writeSync(frameFd, bytes, written); } catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "EAGAIN") throw error;
			Bun.sleepSync(1);
		}
	}
}
