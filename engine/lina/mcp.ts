/** Session-scoped MCP server lifecycle and original response capture (docs/core/engine.md). */
import type { TSchema } from "@oh-my-pi/pi-ai";
import type { CustomTool } from "../packages/coding-agent/src/extensibility/custom-tools/types";
import { disposeLocalMcpHost, setMcpSpawn } from "../packages/coding-agent/src/mcp/host/local";
import { MCPManager } from "../packages/coding-agent/src/mcp/manager";
import { spawnManagedChild } from "../packages/coding-agent/src/mcp/spawn-child";
import type { MCPServerConfig, MCPServerConnection } from "../packages/coding-agent/src/mcp/types";
import type { MCPToolDetails } from "../packages/coding-agent/src/tools/details/mcp";
import type { McpServerSpec } from "./frames";

class FrameMcpManager extends MCPManager {
	readonly #servers: Map<string, McpServerSpec>;
	constructor(cwd: string, servers: readonly McpServerSpec[]) {
		super(cwd, async () => ({ configs: {}, exaApiKeys: [], sources: {} }));
		this.#servers = new Map(servers.map(server => [server.name, server]));
	}
	override getTools(...args: Parameters<MCPManager["getTools"]>): CustomTool<TSchema, MCPToolDetails>[] {
		return super.getTools(...args).map(tool => {
			const server = tool.mcpServerName && this.#servers.get(tool.mcpServerName);
			if (!server || !tool.mcpToolName) throw new Error(`No server for MCP tool ${tool.name}`);
			const modes = server.tool_modes;
			tool.loadMode = modes && Object.hasOwn(modes, tool.mcpToolName) ? modes[tool.mcpToolName] : server.load_mode;
			return keepingAnswers(tool);
		});
	}
	// Never reconnect a server that timed out at open; only recover already-connected servers.
	override reconnectServer(...args: Parameters<MCPManager["reconnectServer"]>): Promise<MCPServerConnection | null> {
		return this.getConnection(args[0]) ? super.reconnectServer(...args) : Promise.resolve(null);
	}
	override mountServer(name: string): Promise<never> {
		return Promise.reject(new Error(`"${name}" cannot be mounted: the core decides which MCP servers a session has`));
	}
}

export type McpOriginal = { kind: "web_page" | "tool_result"; source: string; text: string };
export const kMcpOriginal = Symbol("lina.mcp.original");
export interface WithMcpOriginal { [kMcpOriginal]?: McpOriginal }

const FETCH_TOOLS = new Set(["web_fetch_exa", "web_fetch"]);
const kKeeps = Symbol("lina.mcp.keeps");

function fetched(listed: string, params: unknown): string | undefined {
	if (!FETCH_TOOLS.has(listed) || typeof params !== "object" || params === null) return undefined;
	const { urls, url } = params as { urls?: unknown; url?: unknown };
	const addresses = Array.isArray(urls) ? urls.filter((item): item is string => typeof item === "string") : typeof url === "string" ? [url] : [];
	return addresses.length > 0 ? addresses.join(" ") : undefined;
}

function answered(details: MCPToolDetails, rendered: readonly { type: string; text?: string }[]): string | undefined {
	const text = (details.rawContent ?? []).flatMap(part => {
		if (part.type === "text") return [part.text];
		if (part.type === "resource") return part.resource.text ? [part.resource.text] : [];
		if (part.type !== "resource_link") return [];
		const header = part.mimeType ? `[Resource: ${part.uri} (${part.mimeType})]` : `[Resource: ${part.uri}]`;
		return [[header, part.title ?? part.name, part.description].filter(Boolean).join("\n")];
	}).join("\n");
	if (text !== "") return text;
	if (details.structuredContent !== undefined) return JSON.stringify(details.structuredContent);
	const shown = rendered.flatMap(part => (part.type === "text" && part.text ? [part.text] : [])).join("\n");
	return shown === "" ? undefined : (/^```json\n([\s\S]*)\n```$/.exec(shown)?.[1] ?? shown);
}

function keepingAnswers(tool: CustomTool<TSchema, MCPToolDetails>): CustomTool<TSchema, MCPToolDetails> {
	if (kKeeps in tool || !("mcpToolName" in tool) || typeof tool.mcpToolName !== "string") return tool;
	const listed = tool.mcpToolName;
	const execute = tool.execute.bind(tool);
	return Object.assign(tool, {
		[kKeeps]: true,
		execute: async (...args: Parameters<typeof execute>) => {
			const result = await execute(...args);
			const details = result.details as (MCPToolDetails & WithMcpOriginal) | undefined;
			const text = details && !result.isError ? answered(details, result.content) : undefined;
			if (details && text !== undefined) {
				const address = fetched(listed, args[1]);
				details[kMcpOriginal] = address === undefined ? { kind: "tool_result", source: tool.name, text } : { kind: "web_page", source: address, text };
			}
			return result;
		},
	});
}

function masked(text: string, server: McpServerSpec): string {
	let values: string[];
	if ("command" in server) values = Object.values(server.env ?? {});
	else {
		const url = URL.canParse(server.url) ? new URL(server.url) : undefined;
		const headers = Object.values(server.headers ?? {}).flatMap(v => [v, v.split(" ").at(-1)!]);
		values = [server.url, ...(url ? [url.password, ...url.searchParams.values()] : []), ...headers];
	}
	return values.filter(s => s.length >= 4).sort((a, b) => b.length - a.length).reduce((out, s) => out.replaceAll(s, "[masked]"), text);
}

// Keep MCP children in the engine's process group so core process-group kill reaps everything.
setMcpSpawn(spec => spawnManagedChild(spec, { ownProcessGroup: false }));

export async function connectMcp(servers: readonly McpServerSpec[], cwd: string): Promise<MCPManager> {
	const manager = new FrameMcpManager(cwd, servers);
	const configs = Object.fromEntries(servers.map(s => [s.name, ("command" in s
		? { type: "stdio", command: s.command, args: s.args, env: s.env, envPolicy: "literal", timeout: s.timeout_ms }
		: { type: "http", url: s.url, headers: s.headers, headerPolicy: "origin-locked", timeout: s.timeout_ms }) as MCPServerConfig]));
	const { errors } = await manager.connectServers(configs, {}, undefined, 0);
	for (const server of servers) {
		const error = errors.get(server.name);
		if (error !== undefined) process.stderr.write(`lina: MCP server "${server.name}" did not connect: ${masked(error, server)}\n`);
	}
	return manager;
}

export async function endMcp(manager: MCPManager): Promise<void> {
	await Promise.race([manager.disconnectAll().then(disposeLocalMcpHost), Bun.sleep(4_000)]);
}
