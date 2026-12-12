import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { WORK_ONLY } from "./mode";
import type { SideItem } from "./side";

export type ListName = "settings" | "talks" | "todos" | "desk" | "nodes";
export type TodoPanel = { readonly kind: "chat"; readonly agent: string; readonly card?: string } | { readonly kind: "detail"; readonly id: string };
export type Route =
  | { readonly name: "home" } | { readonly name: Exclude<ListName, "todos"> } | { readonly name: "todos"; readonly panel?: TodoPanel }
  | { readonly name: "goal" | "item"; readonly id: string } | { readonly name: "talk"; readonly id: string; readonly side?: SideItem; readonly card?: string }
  | { readonly name: "setting"; readonly page: string } | { readonly name: "report"; readonly id: string; readonly version?: number }
  | { readonly name: "file"; readonly repo: string; readonly path: string } | { readonly name: "result"; readonly run: string; readonly path: string }
  | { readonly name: "view"; readonly id: string };

const LISTS: readonly ListName[] = ["settings", "talks", "todos", "desk", "nodes"];
const RETIRED_LISTS: Readonly<Record<string, Route>> = { home: { name: "todos" }, running: { name: "todos" }, inbox: { name: "todos" }, today: { name: "todos" }, due: { name: "todos" }, goals: { name: "todos" }, done: { name: "todos" }, status: { name: "settings" } };
const PATHS: Record<string, Route["name"]> = { agents: "talk", goals: "goal", items: "item", cards: "item", group: "item", talk: "talk" };
const SEGMENT: Record<string, string> = { goal: "goals", item: "items", talk: "talk" };
const HIDDEN_IN_WORK: ReadonlySet<Route["name"]> = new Set(["talks", "talk", "settings", "setting", "report", "desk", "file", "view", "nodes"]);

export const isHiddenInWork = (name: Route["name"]) => HIDDEN_IN_WORK.has(name);
export type Tab = "talk" | "work" | "status";
export const tabOf = (route: Route): Tab => (route.name === "talks" || route.name === "talk" ? "talk" : route.name === "settings" || route.name === "setting" || route.name === "nodes" ? "status" : "work");
const versionOf = (q: URLSearchParams) => { const v = q.get("v"); return v && /^[1-9]\d*$/.test(v) ? { version: Number(v) } : {}; };
const segs = (...parts: string[]) => parts.map(encodeURIComponent).join("/");

export function parse(hash: string, workOnly: boolean = WORK_ONLY): Route {
  const root: Route = { name: workOnly ? "todos" : "talks" };
  if (hash === "") return root;
  const [path, query = ""] = hash.replace(/^#\/?/, "").split("?"), parts = path.split("/").filter(Boolean).map(decodeURIComponent), q = new URLSearchParams(query);
  let route: Route = root;
  if (parts.length === 0) route = root;
  else if (parts.length === 1 && Object.hasOwn(RETIRED_LISTS, parts[0])) route = RETIRED_LISTS[parts[0]];
  else if (parts.length === 1 && parts[0] === "todos") {
    const [chat, card, detail] = [q.get("chat"), q.get("card"), q.get("detail")];
    route = chat ? { name: "todos", panel: card ? { kind: "chat", agent: chat, card } : { kind: "chat", agent: chat } } : detail ? { name: "todos", panel: { kind: "detail", id: detail } } : { name: "todos" };
  } else if (parts.length === 1 && parts[0] === "talk") route = { name: "talks" };
  else if (parts.length >= 2 && parts[0] === "talk") route = talkRoute(parts[1], parts.slice(2), q);
  else if (parts.length === 1 && (LISTS as readonly string[]).includes(parts[0]) && parts[0] !== "talks") route = { name: parts[0] as ListName };
  else if (parts[0] === "settings") route = { name: "setting", page: parts.slice(1).join("/") };
  else if (parts[0] === "desk" && parts.length >= 3) route = { name: "file", repo: parts[1], path: parts.slice(2).join("/") };
  else if (parts[0] === "runs" && parts.length >= 3) route = { name: "result", run: parts[1], path: parts.slice(2).join("/") };
  else if (parts.length === 2 && parts[0] === "views") route = { name: "view", id: parts[1] };
  else if (parts.length === 2 && parts[0] === "reports") route = { name: "report", id: parts[1], ...versionOf(q) };
  else if (parts.length === 2 && PATHS[parts[0]] && PATHS[parts[0]] !== "home") route = { name: PATHS[parts[0]], id: parts[1] } as Route;
  return workOnly && isHiddenInWork(route.name) ? { name: "todos" } : route;
}

function sideOf(rest: readonly string[], query: URLSearchParams): SideItem | undefined {
  if (rest.length === 1 && (rest[0] === "me" || rest[0] === "activity")) return { kind: rest[0] === "me" ? "agent" : "activity" };
  if (rest.length === 2 && rest[0] === "items") return { kind: "item", id: rest[1] };
  if (rest.length === 2 && rest[0] === "reports") return { kind: "report", id: rest[1], ...versionOf(query) };
  if (rest.length >= 3 && rest[0] === "runs") return { kind: "result", run: rest[1], path: rest.slice(2).join("/") };
  return undefined;
}
function talkRoute(id: string, rest: readonly string[], query: URLSearchParams): Route {
  const goal = query.get("goal"), card = query.get("card"), side = sideOf(rest, query) ?? (rest.length === 0 && goal ? ({ kind: "item", id: goal } as const) : undefined);
  return { name: "talk", id, ...(side ? { side } : {}), ...(card ? { card } : {}) };
}
function sidePath(side: SideItem): { path: string; query: Record<string, string> } {
  if (side.kind === "agent") return { path: "/me", query: {} };
  if (side.kind === "activity") return { path: "/activity", query: {} };
  if (side.kind === "item") return { path: `/items/${encodeURIComponent(side.id)}`, query: {} };
  if (side.kind === "report") return { path: `/reports/${encodeURIComponent(side.id)}`, query: side.version ? { v: String(side.version) } : {} };
  return { path: `/runs/${segs(side.run, ...side.path.split("/"))}`, query: {} };
}

export function href(route: Route): string {
  switch (route.name) {
    case "home": return "#/";
    case "setting": return `#/settings/${segs(...route.page.split("/"))}`;
    case "talk": { const side = route.side ? sidePath(route.side) : { path: "", query: {} }, query = new URLSearchParams({ ...side.query, ...(route.card ? { card: route.card } : {}) }).toString(); return `#/talk/${encodeURIComponent(route.id)}${side.path}${query ? `?${query}` : ""}`; }
    case "file": return `#/desk/${segs(route.repo, ...route.path.split("/"))}`;
    case "result": return `#/runs/${segs(route.run, ...route.path.split("/"))}`;
    case "view": return `#/views/${encodeURIComponent(route.id)}`;
    case "report": return `#/reports/${encodeURIComponent(route.id)}${route.version ? `?v=${route.version}` : ""}`;
    case "goal": case "item": return `#/${SEGMENT[route.name]}/${encodeURIComponent(route.id)}`;
    case "todos": return !route.panel ? "#/todos" : `#/todos?${new URLSearchParams(route.panel.kind === "detail" ? { detail: route.panel.id } : route.panel.card ? { chat: route.panel.agent, card: route.panel.card } : { chat: route.panel.agent })}`;
    case "talks": return "#/talk";
    default: return `#/${route.name}`;
  }
}

export const isList = (route: Route) => (LISTS as readonly string[]).includes(route.name);
export const isFrame = (route: Route) => route.name === "goal" || route.name === "item" || route.name === "report" || route.name === "file" || route.name === "result" || route.name === "view";
export function sideOfFrame(route: Route): SideItem | undefined {
  if (route.name === "goal" || route.name === "item") return { kind: "item", id: route.id };
  if (route.name === "report") return { kind: "report", id: route.id, ...(route.version ? { version: route.version } : {}) };
  return route.name === "result" ? { kind: "result", run: route.run, path: route.path } : undefined;
}
export function chatSideOf(route: Route, stack: readonly string[]): Route | null {
  const side = sideOfFrame(route);
  if (!side) return null;
  const base = baseOf(route, stack);
  return base.name === "talk" ? { name: "talk", id: base.id, side, ...(base.card ? { card: base.card } : {}) } : null;
}
export function baseOf(route: Route, stack: readonly string[]): Route {
  if (!isFrame(route)) return route;
  for (let i = stack.length - 2; i >= 0; i -= 1) { const below = parse(stack[i]); if (!isFrame(below)) return below; }
  const earlier = stack.length >= 2 ? parse(stack[stack.length - 2]) : null;
  return earlier ? baseOf(earlier, stack.slice(0, -1)) : defaultListFor(route);
}

const DEFAULT_LIST: Partial<Record<Route["name"], Route>> = { setting: { name: "settings" }, file: { name: "desk" }, view: { name: "desk" }, talk: { name: "talks" } };
export const defaultListFor = (route: Route): Route => DEFAULT_LIST[route.name] ?? { name: "todos" };
export interface NavState { readonly stack: readonly string[]; readonly scroll: Readonly<Record<string, number>>; }
const currentHash = () => window.location.hash || href(parse(""));
const readState = (): NavState => { const s = window.history.state as Partial<NavState> | null; return { stack: s?.stack ?? [currentHash()], scroll: s?.scroll ?? {} }; };

function rewriteRoute(): void {
  const current = readState(), hash = currentHash();
  if (WORK_ONLY) {
    if (!isHiddenInWork(parse(hash, false).name)) return;
    const home = href({ name: "home" });
    if (hash === home) return;
    const stack = current.stack.map((e) => (isHiddenInWork(parse(e, false).name) ? home : e));
    window.history.replaceState({ stack: stack.length ? stack : [home], scroll: current.scroll }, "", home);
  } else {
    const side = chatSideOf(parse(hash), current.stack);
    if (!side) return;
    const target = href(side);
    window.history.replaceState({ stack: [...current.stack.slice(0, -1), target], scroll: current.scroll }, "", target);
  }
}

type ScrollReader = () => Record<string, number>;
let readScroll: ScrollReader = () => ({}), ownBack = false;
export const onSaveScroll = (reader: ScrollReader) => { readScroll = reader; };
export type Direction = "push" | "pop" | "none";
export const directionOf = (from: readonly string[], to: readonly string[]): Direction => (to.length > from.length ? "push" : to.length < from.length ? "pop" : "none");
export type Motion = (direction: Direction, apply: () => Promise<void>) => void;
const instant: Motion = (_d, apply) => void apply();
let motion: Motion = instant;
export const onStackMotion = (next: Motion | null) => { motion = next ?? instant; };
const listeners = new Set<(direction?: Direction) => void>();

export function navigate(to: Route | string, options: { replace?: boolean; direction?: Direction } = {}): void {
  const hash = typeof to === "string" ? to : href(to), current = readState();
  window.history.replaceState({ ...current, scroll: readScroll() }, "");
  if (hash === currentHash() && !options.replace) return;
  const stack = options.replace ? [...current.stack.slice(0, -1), hash] : [...current.stack, hash];
  window.history[options.replace ? "replaceState" : "pushState"]({ stack, scroll: {} } satisfies NavState, "", hash);
  const direction = options.direction ?? directionOf(current.stack, stack);
  for (const listener of listeners) listener(direction);
}
export function openTodoPanel(panel: TodoPanel): void {
  const shown = parse(currentHash());
  navigate({ name: "todos", panel }, { replace: shown.name === "todos" && shown.panel !== undefined });
}
export const back = () => { ownBack = true; window.history.back(); };

export function useNav(): { route: Route; state: NavState; hash: string } {
  const read = () => { rewriteRoute(); return { route: parse(currentHash()), state: readState(), hash: currentHash() }; };
  const [nav, setNav] = useState(read), shown = useRef(nav), committed = useRef(nav), settle = useRef<(() => void) | null>(null);
  useLayoutEffect(() => { committed.current = nav; settle.current?.(); settle.current = null; }, [nav]);
  useEffect(() => {
    const update = (direction?: Direction) => {
      const next = read();
      if (next.hash === shown.current.hash && next.state.stack.length === shown.current.state.stack.length) return;
      const way = direction ?? directionOf(shown.current.state.stack, next.state.stack);
      shown.current = next;
      motion(way, () => new Promise<void>((resolve) => { if (committed.current === shown.current) return resolve(); settle.current?.(); settle.current = resolve; setNav(shown.current); }));
    };
    const onHistory = (event: Event) => { const ours = ownBack; if (event.type === "popstate") ownBack = false; update(event.type === "popstate" && !ours ? "none" : undefined); };
    listeners.add(update); window.addEventListener("popstate", onHistory); window.addEventListener("hashchange", onHistory);
    return () => { listeners.delete(update); window.removeEventListener("popstate", onHistory); window.removeEventListener("hashchange", onHistory); settle.current?.(); };
  }, []);
  return nav;
}

export const plainClick = (event: MouseEvent) => !event.defaultPrevented && event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey;
export function linkClick(event: MouseEvent): void {
  if (!plainClick(event)) return;
  const target = ((event.currentTarget as HTMLAnchorElement | null) ?? null)?.getAttribute("href");
  if (!target || !target.startsWith("#/")) return;
  event.preventDefault(); navigate(target);
}
