/** The core's limits on the subagents of one turn, held before each of their model requests (lina#582). */
import type { Agent, AgentMessage, AgentPreModelCallStop } from "@oh-my-pi/pi-agent-core";
import { prompt } from "@oh-my-pi/pi-utils";
import type { SubagentLimits } from "./frames";
import subagentStopped from "./subagent-stopped.md" with { type: "text" };

/** How long a subagent's next request waits for the core to count a call of its own no gate saw (lina#844). */
export const COUNT_WAIT_MS = 60_000;

export class SubagentGate {
	readonly limits: SubagentLimits;
	/** Set by a hold of the turn: each subagent ends at its next request, so the `task` call settles and the session reaches its own gate. */
	paused = false;
	#requests = 0;
	readonly #countWaitMs: number;
	#told = 0;
	// Calls no gate saw, told to the core and not yet counted by it, by the id their `unasked` frame carries. Each wait
	// ends true when the core counted the call, false when a hold, a stop or the next turn ended it.
	readonly #uncounted = new Map<string, { agent: string; counted: PromiseWithResolvers<boolean> }>();
	readonly #answers = new Map<string, number>();
	// Subagents the gate stopped: the stop is an answer with no request behind it, so it is no usage.
	readonly #stopped = new Set<string>();

	constructor(limits: SubagentLimits, countWaitMs = COUNT_WAIT_MS) { this.limits = limits; this.#countWaitMs = countWaitMs; }

	// A stop before a subagent's first request sends no answer, so its id would stay in #stopped past the turn.
	newTurn(): void { this.#release(); this.paused = false; this.#requests = 0; this.#answers.clear(); this.#stopped.clear(); }

	/** A hold or a stop of the turn: each subagent ends at its next request, so none of them waits for a count. */
	pause(): void { this.paused = true; this.#release(); }

	/**
	 * The id of the `unasked` frame of a call of subagent `agent` that no gate saw; its next request waits for the core's
	 * count. Once paused, the next request stops anyway, so nothing waits for the count.
	 */
	told(agent: string): string {
		const id = `u${++this.#told}`;
		if (!this.paused) this.#uncounted.set(id, { agent, counted: Promise.withResolvers() });
		return id;
	}

	/** The core counted the call of `unasked` frame `id`. A hold for a count that ends the turn comes before it. */
	counted(id: string): void { this.#uncounted.get(id)?.counted.resolve(true); this.#uncounted.delete(id); }

	get spent(): boolean { return this.#requests >= this.limits.turn_requests; }

	/**
	 * Each model request of subagent `id` passes here first; every limit is a hard stop whose reason is the subagent's result.
	 * The request waits until the core counted the subagent's calls no gate saw, since a count can end the turn; a count that
	 * does not come in time stops the subagent rather than letting it ask again uncounted.
	 */
	async before(id: string, agent: Agent, signal?: AbortSignal): Promise<AgentPreModelCallStop | undefined> {
		const counted = !this.paused && !signal?.aborted && (await this.#counted(id, signal));
		const answers = this.#answers.get(id) ?? 0, ranOut = answers >= this.limits.answers;
		if (counted && !this.paused && !ranOut && !this.spent) {
			this.#answers.set(id, answers + 1);
			this.#requests++;
			return undefined;
		}
		this.#stopped.add(id);
		const reason = prompt.render(subagentStopped, {
			uncounted: !counted && !this.paused, paused: this.paused, ranOut, sofar: writtenSoFar(agent.state.messages), answers: this.limits.answers, turnRequests: this.limits.turn_requests,
		});
		return { stop: true, reason: reason.trim() };
	}

	async #counted(agent: string, signal?: AbortSignal): Promise<boolean> {
		const own = [...this.#uncounted].filter(([, u]) => u.agent === agent);
		if (own.length === 0) return true;
		const late = Promise.withResolvers<false>(), timer = setTimeout(() => late.resolve(false), this.#countWaitMs);
		const cancelled = () => late.resolve(false);
		signal?.addEventListener("abort", cancelled, { once: true });
		try {
			const all = Promise.all(own.map(([, u]) => u.counted.promise)).then(counts => counts.every(Boolean) && !signal?.aborted);
			const counted = await Promise.race([all, late.promise]);
			// The subagent stops here, so a count that comes later waits for nothing.
			if (!counted) for (const [key] of own) this.#uncounted.delete(key);
			return counted;
		} finally {
			clearTimeout(timer);
			signal?.removeEventListener("abort", cancelled);
		}
	}

	#release(): void { for (const u of this.#uncounted.values()) u.counted.resolve(false); this.#uncounted.clear(); }

	/** Whether an answer of subagent `id` with `stopReason` is the gate's stop rather than a model request. */
	stopped(id: string, stopReason: string): boolean { return stopReason === "aborted" && this.#stopped.delete(id); }
}

function writtenSoFar(messages: readonly AgentMessage[]): string {
	return messages.flatMap(m => (m.role === "assistant" ? m.content : []))
		.flatMap(p => (p.type === "text" && p.text.trim() ? [p.text.trim()] : [])).join("\n\n");
}
