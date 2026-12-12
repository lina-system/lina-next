import { type } from "@oh-my-pi/omptype";
import type { Tool } from "@oh-my-pi/pi-ai";
import { prompt } from "@oh-my-pi/pi-utils";
import type { CustomTool } from "../packages/coding-agent/src/extensibility/custom-tools/types";
import { TOOL_SEARCH } from "./frames";
import description from "./tool-search.md" with { type: "text" };

const parameters = type({ query: "string" });

export function isToolSearch(tool: Pick<Tool, "name" | "parameters">): boolean {
	return tool.name === TOOL_SEARCH && tool.parameters === parameters;
}

export function toolCatalog(tools: readonly Pick<CustomTool, "name" | "loadMode">[]) {
	const names = tools.filter(t => t.loadMode === "discoverable").map(t => t.name).sort();
	if (!names.length) return undefined;
	const schemas = new Map<string, Tool>();
	let listed: Tool[] | undefined;
	const search: CustomTool<typeof parameters> = {
		name: TOOL_SEARCH, label: "Find a tool", approval: "read", parameters,
		description: prompt.render(description, { names: names.join(", ") }).trim(),
		async execute(_id, { query }) {
			const needle = query.trim().toLowerCase();
			const words = needle.split(/\s+/);
			const exact = schemas.get(query.trim());
			const matches = exact ? [exact] : [...schemas.values()].filter(tool => {
				const text = `${tool.name} ${tool.description}`.toLowerCase();
				return needle && words.every(word => text.includes(word));
			});
			const result = matches.length === 1 ? matches[0] : { matches: matches.map(tool => tool.name) };
			return { content: [{ type: "text", text: JSON.stringify(result) }] };
		},
	};
	return {
		search,
		toolsForRequest(all: Tool[]) {
			if (!listed) {
				const byName = new Map(all.map(tool => [tool.name, tool]));
				for (const name of names) {
					const tool = byName.get(name);
					if (tool) schemas.set(name, tool);
				}
				listed = all.filter(tool => !schemas.has(tool.name));
			}
			return listed;
		},
	};
}
