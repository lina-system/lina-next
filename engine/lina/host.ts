/** One session driven by wire frames (docs/core/engine.md). */
import * as path from "node:path";
import { ThinkingLevel } from "@oh-my-pi/pi-agent-core";
import { type Api, type AssistantMessage, type AssistantMessageEvent, AuthStorage } from "@oh-my-pi/pi-ai";
import { sendsImageInputOnWire } from "@oh-my-pi/pi-ai/providers/vision-guard";
import { extractRetryHint, logger, prompt } from "@oh-my-pi/pi-utils";
import { ModelRegistry } from "../packages/coding-agent/src/config/model-registry";
import { setCommandConfigValuesEnabled } from "../packages/coding-agent/src/config/resolve-config-value";
import { Settings } from "../packages/coding-agent/src/config/settings";
import { heldShellProcesses } from "../packages/coding-agent/src/exec/bash-executor";
import { listLeftoverProcesses } from "../packages/coding-agent/src/exec/session-processes";
import type { MCPManager } from "../packages/coding-agent/src/mcp/manager";
import { createAgentSession, DISKLESS_SESSION_OPTIONS } from "../packages/coding-agent/src/sdk";
import type { AgentSession, AgentSessionEvent } from "../packages/coding-agent/src/session/agent-session";
import { setLongReplyMask } from "../packages/coding-agent/src/session/async-job-delivery";
import { createInterruptedToolResults, createInterruptedTurnAbortMessage } from "../packages/coding-agent/src/session/exit-diagnostics";
import { SessionManager } from "../packages/coding-agent/src/session/session-manager";
import { RpcSessionSettleWatcher } from "../packages/coding-agent/src/session/session-settle";
import { cfgImagesBlockImages } from "../packages/coding-agent/src/session/settings";
import { loadBundledAgents } from "../packages/coding-agent/src/task/agents";
import { TASK_SUBAGENT_EVENT_CHANNEL, TASK_SUBAGENT_LIFECYCLE_CHANNEL, type HostedSubagents, type SubagentEventPayload, type SubagentLifecyclePayload } from "../packages/coding-agent/src/task/types";
import { setHostCommandEnv } from "../packages/coding-agent/src/tools/bash";
import { kReadOriginals, type WithReadOriginals } from "../packages/coding-agent/src/tools/details/read-originals";
import { setReadPathVariantsEnabled } from "../packages/coding-agent/src/tools/path-utils";
import { setSearchGate } from "../packages/coding-agent/src/tools/search-gate";
import { EventBus } from "../packages/coding-agent/src/utils/event-bus";
import { createEndedResultsExtension, endedResults } from "./ended";
import {
	type CoreFrame, type Effort, type EngineFrame, FrameError, type MaskedFrame, nonNegativeMs, type OpenFrame,
	type ReadFrame, retryAfterMs, type RetryFrame, type SayFrame, sendFrame, type SettledError, type ToolResultFrame, type VerdictFrame,
} from "./frames";
import {
	createAskExtension, createDepthExtension, createHostTools, createMaskExtension, createScratchNoteExtension, createSearchGate, createToolLimitExtension, createTurnBudgetExtension, maskText,
	Replies,
} from "./host-tools";
import { connectMcp, endMcp, kMcpOriginal, type WithMcpOriginal } from "./mcp";
import { toolCatalog } from "./tool-search";
import { resultBound } from "./result-bound";
import { FrameSessionStorage } from "./session-lines";
import subagentBlock from "./subagent-block.md" with { type: "text" };
import { SubagentGate } from "./subagents";

const SECRET_MASK = "«redacted-secret»";
const WHOLE_LIMIT = 8 * 1024 * 1024;
const NO_HANDLER_TIMEOUT_MS = 2 ** 31 - 1;
const THINKING: Record<Effort, ThinkingLevel> = {
	none: ThinkingLevel.Off, minimal: ThinkingLevel.Minimal, low: ThinkingLevel.Low,
	medium: ThinkingLevel.Medium, high: ThinkingLevel.High, xhigh: ThinkingLevel.XHigh, max: ThinkingLevel.Max,
};
type FollowingFrame = Exclude<CoreFrame, { type: "open" | "line" }>;
type Turn = { phase: "idle" } | { phase: "running"; id: number; hold?: "armed" | "reached" | "sent" } | { phase: "stopping"; id: number; held: Array<SayFrame | RetryFrame> };

export class Engine {
	readonly #session: AgentSession;
	readonly #results: Replies<ToolResultFrame>;
	readonly #verdicts: Replies<VerdictFrame>;
	readonly #masks: Replies<MaskedFrame>;
	readonly #settle: RpcSessionSettleWatcher;
	readonly #send: (frame: EngineFrame) => void;
	#mcp: MCPManager | undefined;
	#turn: Turn = { phase: "idle" };
	#turnCount = 0;
	#agentStarted = false;
	#says = 0;
	#queuing = new Set<Promise<void>>();
	// Subagent id to the id of the `task` call that started it: the call whose tool row a subagent's reads are kept under.
	#subagentCalls = new Map<string, string>();
	readonly #subagents: SubagentGate;
	#failure: SettledError | undefined;
	#lastAnswer: AssistantMessage | undefined;
	#streaming: { answer: number; textParts: number; firstTokenMs?: number } | undefined;

	constructor(
		session: AgentSession, results: Replies<ToolResultFrame>, verdicts: Replies<VerdictFrame>, masks: Replies<MaskedFrame>, subagents: SubagentGate,
		send: (frame: EngineFrame) => void = sendFrame,
	) {
		this.#session = session; this.#results = results; this.#verdicts = verdicts; this.#masks = masks; this.#subagents = subagents; this.#send = send;
		this.#settle = new RpcSessionSettleWatcher(session, () => this.#agentSettled());
		session.subscribe(event => this.#onEvent(event));
		// Installed upfront so no timeout bypasses hold; a hold reaches the subagents through their own gate (SubagentGate).
		session.agent.addBeforeModelCall(() => this.#gate());
	}

	static async start(open: OpenFrame, agentDir: string, stored: readonly string[]): Promise<Engine> {
		setCommandConfigValuesEnabled(false);
		setReadPathVariantsEnabled(false);
		const index = open.models.findIndex(spec => spec.id === open.model);
		const settings = Settings.isolated({
			"extensionHandlers.toolCallTimeoutMs": NO_HANDLER_TIMEOUT_MS, "retry.enabled": false, "retry.maxHttpAttempts": 1,
			"launch.enabled": false, "task.workerThreads": 0, "task.isolation.enabled": false, "read.recoverMissingPath": false,
			"async.enabled": false, "bash.autoBackground.enabled": false, "bash.remindBackground": false, "compaction.enabled": false,
			"compaction.supersedeReads": false, "compaction.dropUseless": false, "model.loopGuard.enabled": false,
			// The core counts every call of a turn by itself (docs/core/engine.md); two guards would end a turn at two counts.
			"model.toolCallLoopGuard.enabled": false,
			"images.describeForTextModels": false, "magicKeywords.enabled": false, "todo.reminders": false,
			// A spilled view (10 KB of head and of tail) and a read page, which stops at the threshold, stay under the result bound.
			"tools.artifactSpillThreshold": 24, "tools.artifactHeadBytes": 10, "tools.artifactTailBytes": 10,
			// Keep subagents on the main thread for the ask hook and on the turn's model, with no auto-tier extra model requests.
			"task.agentModelOverrides": Object.fromEntries(
				[...loadBundledAgents(), ...open.agents].map(agent => [agent.name, `lina-${index}/${open.model}:${THINKING[open.effort]}`]),
			),
			"task.maxConcurrency": open.subagents.at_once,
			// One past the core's depth: a subagent at that depth keeps `task`, so its tools are its parent's; createDepthExtension refuses the call.
			"task.maxRecursionDepth": open.subagents.depth + 1,
			"worktree.clone": false, "mcp.shared": false, "tools.commands": false,
		});
		const authStorage = await AuthStorage.create(path.join(agentDir, "agent.db"));
		const modelRegistry = new ModelRegistry(authStorage, path.join(agentDir, "models.yml"), {
			ignoreLocalModelConfig: true, settings, cacheDbPath: path.join(agentDir, "models.db"),
		});
		open.models.forEach((spec, i) => {
			const provider = `lina-${i}`, apiKey = spec.api_key ?? "N/A";
			authStorage.keys.setRuntime(provider, apiKey);
			modelRegistry.registerProvider(provider, {
				baseUrl: spec.base_url, apiKey, api: spec.api as Api, headers: { "session-id": open.session },
				models: [{
					id: spec.id, name: spec.id, reasoning: spec.reasoning, input: spec.images ? ["text", "image"] : ["text"],
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: spec.context_window, maxTokens: spec.max_output,
				}],
			});
		});
		const model = index < 0 ? undefined : modelRegistry.find(`lina-${index}`, open.model);
		if (!model) throw new FrameError("failed", `open.model "${open.model}" is not in open.models`);

		const [results, verdicts, masks] = [new Replies<ToolResultFrame>("c"), new Replies<VerdictFrame>("a"), new Replies<MaskedFrame>("m")];
		// The files each search shows, by call, so its result is masked by what they hold.
		const searched = new Map<string, Set<string>>();
		setSearchGate(createSearchGate(verdicts, searched));
		setLongReplyMask(text => maskText(masks, text));
		const hostToolNames = new Set(open.tools.map(t => t.name)), cwd = process.cwd();
		const storage = new FrameSessionStorage(), sessionDir = path.join(agentDir, "sessions");
		// The conversation's own folder, whether this is its first turn or a later one: the saved outputs a turn names stay readable
		// in the turns after it. With no stored lines the file is missing, so `open` starts a new session at that path.
		const file = path.join(sessionDir, `${open.session}.jsonl`);
		if (stored.length > 0) storage.seed(file, stored);
		const sessionManager = await SessionManager.open(file, sessionDir, storage, { initialCwd: cwd, suppressBreadcrumb: true });
		if (stored.length > 0) {
			const branch = sessionManager.getBranch();
			const abort = createInterruptedTurnAbortMessage(branch, { api: model.api, provider: model.provider, model: model.id }, { assumeExit: true });
			if (abort) {
				for (const r of createInterruptedToolResults(branch)) sessionManager.appendMessage(r);
				sessionManager.appendMessage(abort);
			}
		} else await sessionManager.ensureOnDisk();
		setHostCommandEnv(open.env, SECRET_MASK);
		const mcp = open.mcp_servers.length > 0 ? await connectMcp(open.mcp_servers, cwd) : undefined;
		let session: AgentSession;
		const subagentEvents = new EventBus(), gate = new SubagentGate(open.subagents), boundToolResult = resultBound(open.result_max);
		const hostedSubagents: HostedSubagents = {
			agents: open.agents.map(agent => ({ name: agent.name, description: agent.description, systemPrompt: agent.prompt, source: "bundled" })),
			systemPrompt: (role, context) => [open.system_prompt, prompt.render(subagentBlock, { role: role.trim(), context }).trim()],
			customTools: createHostTools(open.tools, results, true), toolCatalog,
			beforeRequest: (id, agent, signal) => gate.before(id, agent, signal),
			boundToolResult,
		};
		try {
			({ session } = await createAgentSession({
				cwd, agentDir, settings, authStorage, modelRegistry, model, subagentEventBus: subagentEvents,
				systemPrompt: open.system_prompt, thinkingLevel: THINKING[open.effort], customTools: createHostTools(open.tools, results),
				hostedSubagents, boundToolResult,
				extensions: [
					createTurnBudgetExtension(() => gate.spent, open.subagents.turn_requests),
					createAskExtension(hostToolNames, verdicts, gate), createDepthExtension(open.subagents.depth), createScratchNoteExtension(), createToolLimitExtension(open.tool_limit),
					createMaskExtension(hostToolNames, masks, Object.keys(open.env).length > 0, searched),
					createEndedResultsExtension(endedResults(stored.slice(0, open.ended_lines))),
				],
				sessionManager, ...DISKLESS_SESSION_OPTIONS, ...(mcp && { enableMCP: true, mcpManager: mcp, mcpTools: mcp.getTools() }),
				hasUI: false, autoTitle: false, cacheWarming: "off", noDateCwdReminder: true,
			}));
		} catch (error) { if (mcp) await endMcp(mcp); throw error; }
		session.agent.setSteerSkipsWaitingCalls(true);
		const engine = new Engine(session, results, verdicts, masks, gate);
		subagentEvents.on(TASK_SUBAGENT_LIFECYCLE_CHANNEL, payload => engine.#subagentStarted(payload as SubagentLifecyclePayload));
		subagentEvents.on(TASK_SUBAGENT_EVENT_CHANNEL, payload => engine.#subagentEvent(payload as SubagentEventPayload));
		engine.#mcp = mcp;
		return engine;
	}

	handle(frame: FollowingFrame): void {
		if (frame.type === "say" || frame.type === "retry") {
			if (this.#turn.phase === "stopping") this.#turn.held.push(frame);
			else if (frame.type === "say") this.#say(frame);
			else this.#retry(frame);
		} else if (frame.type === "stop") this.#stop();
		else if (frame.type === "hold") { if (this.#turn.phase === "running") { this.#turn.hold ??= "armed"; this.#subagents.pause(); } }
		else if (frame.type === "tool_result") this.#results.deliver(frame.id, frame);
		else if (frame.type === "verdict") this.#verdicts.deliver(frame.id, frame);
		else if (frame.type === "counted") this.#subagents.counted(frame.id);
		else this.#masks.deliver(frame.id, frame);
	}

	async endMcp(): Promise<void> { if (this.#mcp) await endMcp(this.#mcp); }
	async close(): Promise<void> { await this.endMcp(); await this.#session.dispose(); }

	#say(frame: SayFrame): void {
		this.#says++;
		const text = frame.notes === undefined ? frame.text : `${frame.notes}\n\n${frame.text}`;
		if (this.#turn.phase === "running") {
			if (this.#turn.hold === "reached" || this.#turn.hold === "sent") return;
			const id = this.#turn.id;
			const queued = (frame.when === "now" ? this.#session.steer(text, frame.images, { keepBytes: true }) : this.#session.followUp(text, frame.images))
				.catch(error => this.#failed(id, error)).finally(() => this.#queuing.delete(queued));
			this.#queuing.add(queued);
			return;
		}
		const id = this.#start();
		this.#session.prompt(text, { images: frame.images, acceptTerminalEmptyStop: frame.may_end_empty }).catch(error => this.#failed(id, error));
	}

	#retry(frame: RetryFrame): void {
		this.#says++;
		if (frame.images === false) cfgImagesBlockImages.override(this.#session.settings, true);
		if (this.#turn.phase !== "idle") return;
		const failure = this.#failure, reopened = this.#turnCount === 0, id = this.#start();
		const nothing = () => this.#failed(id, "there is no failed turn to run again", failure);
		if (!failure && !reopened) return nothing();
		this.#session.retry({ replayTools: false, acceptTerminalEmptyStop: frame.may_end_empty })
			.then(async started => { if (started) await this.#session.waitForIdle(); if (!this.#agentStarted) nothing(); })
			.catch(error => { logger.error("lina: the retry did not run", { error: String(error) }); nothing(); });
	}

	#gate(): { stop: true } | undefined {
		const turn = this.#turn;
		if (turn.phase !== "running" || !turn.hold) return undefined;
		if (turn.hold === "armed") {
			const sid = this.#session.sessionManager.getSessionId();
			if (listLeftoverProcesses(sid, heldShellProcesses(sid), []).length > 0) return undefined;
			turn.hold = "reached";
			this.#session.clearQueue();
		}
		return { stop: true };
	}

	async #held(id: number): Promise<void> {
		await this.#session.settleInFlightMessagePersistence();
		const turn = this.#turn;
		if (turn.phase !== "running" || turn.id !== id || turn.hold !== "reached") return;
		turn.hold = "sent";
		this.#send({ type: "held" });
	}

	#start(): number {
		const id = ++this.#turnCount;
		this.#turn = { phase: "running", id };
		this.#subagents.newTurn();
		this.#agentStarted = false; this.#lastAnswer = undefined; this.#failure = undefined;
		return id;
	}

	#stop(): void {
		if (this.#turn.phase === "idle") return;
		if (this.#turn.phase === "stopping") { this.#says += this.#turn.held.length; this.#turn.held.length = 0; return; }
		const id = this.#turn.id;
		this.#turn = { phase: "stopping", id, held: [] };
		void this.#abort(id);
	}

	async #abort(id: number): Promise<void> {
		const err = new Error("stopped");
		this.#results.cancelAll(err); this.#verdicts.cancelAll(err); this.#masks.cancelAll(err); this.#subagents.pause();
		if (this.#queuing.size > 0) await Promise.all(this.#queuing);
		this.#session.clearQueue();
		await this.#session.abort();
		await this.#settle.check();
		this.#settled(id);
	}

	#onEvent(event: AgentSessionEvent): void {
		this.#settle.observe(event);
		if (event.type === "agent_start") this.#agentStarted = true;
		else if (event.type === "message_update") this.#streamed(event.assistantMessageEvent);
		else if (event.type === "message_end" && event.message.role === "assistant") this.#answered(event.message);
		else if (event.type === "tool_execution_end" && !event.isError) this.#emitRead(event.toolName, event.toolCallId, event.result);
	}

	#emitRead(tool: string, call: string, result: unknown): void {
		const r = result as { content?: { type: string; text?: string }[]; details?: WithReadOriginals & WithMcpOriginal & { error?: string } } | undefined;
		if (tool === "read") {
			for (const { kind, source, text } of r?.details?.[kReadOriginals] ?? []) if (text !== "") this.#sendRead(tool, call, kind, source, text);
			delete r?.details?.[kReadOriginals];
		} else if (tool === "web_search" && r?.details?.error === undefined) {
			const text = (r?.content ?? []).flatMap(p => (p.type === "text" && p.text ? [p.text] : [])).join("\n");
			if (text !== "") this.#sendRead(tool, call, "tool_result", tool, text);
		} else if (r?.details?.[kMcpOriginal]) {
			const o = r.details[kMcpOriginal];
			this.#sendRead(tool, call, o.kind, o.source, o.text);
			delete r.details[kMcpOriginal];
		}
	}

	#streamed(event: AssistantMessageEvent): void {
		if (event.type !== "text_start" && event.type !== "text_delta" && event.type !== "toolcall_delta") return;
		const { timestamp } = event.partial;
		if (this.#streaming?.answer !== timestamp) this.#streaming = { answer: timestamp, textParts: 0 };
		const streaming = this.#streaming, answer = String(timestamp);
		if (event.type === "text_start") { if (streaming.textParts++ > 0) this.#send({ type: "piece", answer, text: "\n" }); return; }
		streaming.firstTokenMs ??= nonNegativeMs(Date.now() - timestamp);
		if (event.type === "text_delta") this.#send({ type: "piece", answer, text: event.delta });
	}

	#answered(message: AssistantMessage): void {
		this.#lastAnswer = message;
		const streaming = this.#streaming;
		this.#streaming = undefined;
		const firstTokenMs = streaming && streaming.answer === message.timestamp ? streaming.firstTokenMs : undefined;
		this.#sendUsage(message, firstTokenMs);
	}

	// The `started` frame of a subagent comes before its first event, and names the call of this session that started it.
	#subagentStarted({ id, status, parentToolCallId }: SubagentLifecyclePayload): void {
		if (status === "started" && parentToolCallId !== undefined) this.#subagentCalls.set(id, parentToolCallId);
	}

	// A subagent's request is spent on the turn that started it, but it is not this session's last answer and not its stream.
	// What it reads is kept under the `task` call that started it, which is the call with a row in the conversation.
	#subagentEvent({ id, event }: SubagentEventPayload): void {
		if (event.type === "message_end" && event.message.role === "assistant") {
			if (!this.#subagents.stopped(id, event.message.stopReason)) this.#sendUsage(event.message, undefined, true);
		}
		else if (event.type === "tool_execution_end" && !event.isError) {
			const call = this.#subagentCalls.get(id);
			if (call !== undefined) this.#emitRead(event.toolName, call, event.result);
		}
	}

	#sendUsage(message: AssistantMessage, firstTokenMs?: number, subagent?: true): void {
		const { usage } = message;
		this.#send({
			type: "usage", model: message.model, input: usage.input, output: usage.output, cache_read: usage.cacheRead, cache_write: usage.cacheWrite,
			...(usage.cost.total > 0 && { cost: usage.cost.total }), started_at: message.timestamp, duration_ms: nonNegativeMs(Date.now() - message.timestamp),
			...(firstTokenMs !== undefined && { first_token_ms: firstTokenMs }), failed: message.stopReason === "error", ...(subagent && { subagent }),
		});
	}

	#sendRead(tool: string, call: string, kind: ReadFrame["kind"], source: string, text: string): void {
		const stored = text.replaceAll("\0", "\ufffd"), bytes = Buffer.byteLength(stored);
		this.#send({ type: "read", tool, call, kind, source, ...(bytes > WHOLE_LIMIT ? { sha256: new Bun.CryptoHasher("sha256").update(stored).digest("hex"), bytes } : { text: stored }) });
	}

	#agentSettled(): void {
		const turn = this.#turn;
		if (turn.phase === "idle" || !this.#agentStarted) return;
		if (turn.phase === "running" && (turn.hold === "reached" || turn.hold === "sent")) void this.#held(turn.id);
		else this.#settled(turn.id);
	}

	#finishTurn(outcome: "completed" | "stopped" | "failed", error?: SettledError): void {
		this.#turn = { phase: "idle" };
		const says = this.#says;
		this.#says = 0;
		this.#send(error ? { type: "settled", says, outcome, error } : { type: "settled", says, outcome });
	}

	#settled(id: number): void {
		const turn = this.#turn;
		if (turn.phase === "idle" || turn.id !== id) return;
		const answer = this.#lastAnswer;
		if (turn.phase === "stopping" || answer?.stopReason === "aborted") {
			this.#finishTurn("stopped");
			if (turn.phase === "stopping") for (const held of turn.held) this.handle(held);
			return;
		}
		if (answer?.stopReason !== "error") return this.#finishTurn("completed");
		const message = answer.errorMessage ?? "the model call failed", retryAfter = extractRetryHint(undefined, message);
		const error: SettledError = {
			message, ...(answer.errorStatus !== undefined && { status: answer.errorStatus }),
			...(retryAfter !== undefined && { retry_after_ms: retryAfterMs(retryAfter) }), ...(this.#sentImages() && { images: true }),
		};
		this.#failure = error;
		this.#finishTurn("failed", error);
	}

	#sentImages(): boolean {
		const model = this.#session.model;
		if (!model || !sendsImageInputOnWire(model) || cfgImagesBlockImages.get(this.#session.settings)) return false;
		return this.#session.messages.some(m => "content" in m && Array.isArray(m.content) && m.content.some(p => p.type === "image"));
	}

	#failed(id: number, error: unknown, again?: SettledError): void {
		if (this.#turn.phase !== "running" || this.#turn.id !== id) return;
		const failed = again ?? { message: error instanceof Error ? error.message : String(error) };
		this.#failure = again;
		this.#finishTurn("failed", { ...failed, model_call: false });
	}
}
