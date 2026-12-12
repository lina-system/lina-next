/** A subagent's next model request waits until the core counted each of its calls no gate saw (lina#844). */
import { describe, expect, test } from "bun:test";
import type { Agent } from "@oh-my-pi/pi-agent-core";
import { parseCoreFrame } from "../frames";
import { SubagentGate } from "../subagents";

const limits = { depth: 1, at_once: 4, answers: 30, turn_requests: 120 };
const agent = { state: { messages: [] } } as unknown as Agent;

async function settled<T>(waiting: Promise<T>): Promise<T | "waiting"> {
	return Promise.race([waiting, Bun.sleep(50).then(() => "waiting" as const)]);
}

describe("a subagent's next request waits for the core's count", () => {
	test("it waits until the core counted its call, then goes on", async () => {
		const gate = new SubagentGate(limits);
		const id = gate.told("s1");
		const before = gate.before("s1", agent);
		expect(await settled(before)).toBe("waiting");
		gate.counted(id);
		expect(await before).toBeUndefined();
	});

	test("a hold that comes before the count stops it, with no request", async () => {
		const gate = new SubagentGate(limits);
		gate.told("s1");
		const before = gate.before("s1", agent);
		gate.pause();
		expect(await before).toEqual({ stop: true, reason: expect.stringContaining("paused") });
		expect(gate.stopped("s1", "aborted")).toBe(true);
	});

	test("each subagent waits only for its own calls, and two calls with one call id are told apart", async () => {
		const gate = new SubagentGate(limits);
		const [first, second] = [gate.told("s1"), gate.told("s2")];
		expect(first).not.toBe(second);
		const [one, two] = [gate.before("s1", agent), gate.before("s2", agent)];
		gate.counted(second);
		expect(await two).toBeUndefined();
		expect(await settled(one)).toBe("waiting");
		gate.counted(first);
		expect(await one).toBeUndefined();
	});

	test("a next turn ends an earlier turn's wait with a stop, not as a count", async () => {
		const gate = new SubagentGate(limits);
		gate.told("s1");
		const before = gate.before("s1", agent);
		gate.newTurn();
		expect((await before)?.stop).toBe(true);
		expect(await gate.before("s2", agent)).toBeUndefined();
	});

	test("a call told after the hold leaves nothing to wait for: the next request stops at once", async () => {
		const gate = new SubagentGate(limits);
		gate.pause();
		gate.told("s1");
		expect(await settled(gate.before("s1", agent))).toEqual({ stop: true, reason: expect.stringContaining("paused") });
	});

	test("a cancelled subagent stops waiting, with no request", async () => {
		const gate = new SubagentGate(limits);
		gate.told("s1");
		const cancel = new AbortController();
		const before = gate.before("s1", agent, cancel.signal);
		cancel.abort();
		expect((await before)?.stop).toBe(true);
	});

	test("a count that never comes stops the subagent, with no request", async () => {
		const gate = new SubagentGate(limits, 30);
		gate.told("s1");
		expect(await gate.before("s1", agent)).toEqual({ stop: true, reason: expect.stringContaining("did not confirm its last call") });
	});

	test("the core's counted frame is read", () => {
		expect(parseCoreFrame('{"type":"counted","id":"u1"}')).toEqual({ type: "counted", id: "u1" });
		expect(() => parseCoreFrame('{"type":"counted"}')).toThrow();
	});
});
