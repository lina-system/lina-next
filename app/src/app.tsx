import type { ComponentChildren, RefObject } from "preact";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "preact/hooks";
import { conversationItems, reportKey, SETTINGS_HISTORY } from "./api/client";
import { HttpSource, type AppLabel } from "./data/http-source";
import { LIVE_SETTLE_MS, startLive } from "./data/live";
import { nextSeen, readSeen, writeSeen } from "./data/seen";
import { nowSeconds } from "./data/source";
import { useClock, useStore, type Store, type Want } from "./data/store";
import { forgetToken, readToken } from "./data/token";
import { WORK_ONLY } from "./mode";
import { buildModel, chatHolding, firstChat, type Model } from "./model";
import { todoTitle } from "./model/todos";
import { browserPushHost, type OpenRequest, type PushHost } from "./push";
import { ReportView, useInspectorWidth, useSheetDrag } from "./report/viewer";
import { back, baseOf, defaultListFor, href, isFrame, isHiddenInWork, isList, navigate, onSaveScroll, onStackMotion, parse, tabOf, useNav, type Route, type Tab } from "./router";
import { Bell } from "./screens/bell";
import { AppSidebar, Sidebar } from "./screens/chat-list";
import { DeskScreen } from "./screens/desk";
import { DeskFileScreen } from "./screens/desk-file";
import { ViewRoute } from "./views/view-route";
import { ItemScreen } from "./screens/details";
import { NodesScreen } from "./screens/nodes";
import { RollbackSheet, SettingPage, settingParent, SettingsScreen, settingTitle } from "./screens/settings";
import { SidePanel } from "./screens/side-panel";
import { AgentTalk, TalkHead, TalkPanelButton } from "./screens/talk";
import { TodoListScreen, TodoPanelBody, TodoPanelHead } from "./screens/todo-list";
import { slideMotion } from "./stack-motion";
import { bindSwipeBack, isStandalone, stackBusy } from "./swipe-back";
import { TokenEntry } from "./token-entry";
import { ActionsCtx, useActions, useActionsFor } from "./ui/actions";
import { BackIcon, MenuIcon } from "./ui/icons";
import { InstallLabel } from "./ui/install-label";
import { Ctx, SeenCtx, useApp, useDismiss, useMedia, type AppContext } from "./ui/parts";
import { PushCtx, usePushFor } from "./ui/push-row";
import { SettingsCtx, useSettingsEditsFor } from "./ui/settings-edits";
import { SideNavCtx, useSideNav, useSideNavFor } from "./ui/side-nav";
import { REPORT_WORD, SEP, W, VIEW_WORD } from "./words";

export const WIDE_QUERY = "(min-width: 900px)";
const useWide = () => useMedia(WIDE_QUERY, window.innerWidth >= 900);

export function titleOf(route: Route, model: Model, store: Store): string {
  switch (route.name) {
    case "home": return W.tabWork;
    case "settings": case "todos": case "desk": case "nodes": return W[route.name];
    case "talks": return W.talk;
    case "talk": return model.names.get(route.id) ?? W.talk;
    case "setting": return settingTitle(route.page);
    case "goal": case "item": {
      const item = store.get("item", route.id), goal = item?.goal_id ? (store.get("item", item.goal_id)?.title ?? model.items.get(item.goal_id)?.title) : undefined;
      return (item && todoTitle(item, goal)) ?? model.items.get(route.id)?.title ?? (route.name === "goal" ? W.goals : W.todo);
    }
    case "report": return store.get("report", reportKey(route.id, route.version))?.title ?? store.get("report", route.id)?.title ?? REPORT_WORD.report;
    case "file": case "result": return route.path.slice(route.path.lastIndexOf("/") + 1);
    case "view": return VIEW_WORD.view;
  }
}

function itemWants(id: string, store: Store): Want {
  const item = store.get("item", id);
  return [["item", id], ...(item?.conversation_id ? ([["items", conversationItems(item.conversation_id)]] as const) : []), ...(!WORK_ONLY && item?.kind === "task" ? ([["reports", id]] as const) : [])];
}

function wantsFor(route: Route, store: Store): Want {
  if (route.name === "goal" || route.name === "item") return itemWants(route.id, store);
  if (route.name === "todos" && route.panel?.kind === "detail") return itemWants(route.panel.id, store);
  if (WORK_ONLY) return [];
  if (route.name === "talk") return route.side?.kind === "item" ? itemWants(route.side.id, store) : route.side?.kind === "report" ? [["report", reportKey(route.side.id, route.side.version)]] : [];
  if (route.name === "report") return [["report", reportKey(route.id, route.version)]];
  if (route.name === "desk" || route.name === "file" || route.name === "view") return [["desk"]];
  if (route.name === "nodes") return [["settings"], ["devices"]];
  if (route.name === "settings" || route.name === "setting") {
    const want: Want = [["settings"], ["settingsModels"], ["devices"], ["status"], ["settingsHistory", SETTINGS_HISTORY.recent]];
    return route.name === "setting" && route.page === "history" ? [...want, ["settingsHistory", SETTINGS_HISTORY.all]] : want;
  }
  return [];
}

function Screen({ route }: { route: Route }) {
  if (WORK_ONLY && (route.name === "talks" || route.name === "talk" || route.name === "settings" || route.name === "setting" || route.name === "report")) return <TodoListScreen />;
  switch (route.name) {
    case "home": case "todos": return <TodoListScreen />;
    case "talks": return <NoChat />;
    case "desk": return <DeskScreen />;
    case "nodes": return <NodesScreen />;
    case "talk": return <AgentTalk key={route.id} agent={route.id} card={route.card} />;
    case "settings": return <SettingsScreen />;
    case "setting": return <SettingPage page={route.page} />;
    case "goal": case "item": return <ItemScreen id={route.id} />;
    case "report": return <PanelReport id={route.id} version={route.version} />;
    case "file": return <DeskFileScreen key={href(route)} path={route.path} read={(s) => s.deskFile(route.repo, route.path)} />;
    case "result": return <DeskFileScreen key={href(route)} path={route.path} read={(s) => s.runFile(route.run, route.path)} />;
    case "view": return <ViewRoute key={route.id} id={route.id} />;
  }
}

function NoChat() {
  const { model, store } = useApp(), none = store.status("items") === "ok" && store.status("agents") === "ok" && !model.agents.length;
  return <p class="empty" data-testid="no-chat">{none || (store.version > 0 && store.unread()) ? "" : W.loading}</p>;
}

function PanelReport({ id, version }: { id: string; version?: number }) {
  const { wide } = useApp(), close = () => {
    const stack = (window.history.state as { stack?: readonly string[] } | null)?.stack ?? [];
    if (stack.length > 1) back(); else navigate(defaultListFor({ name: "report", id }), { replace: true });
  };
  return <ReportView id={id} version={version} onClose={wide ? close : undefined} onEscape={close} />;
}

const STALE_AFTER_S = 30, vouchedAt = new WeakMap<Store, number>();
export function Freshness() {
  const { model, store, now, wide } = useApp();
  const current = store.live === "open" && !store.catchingUp && !store.boardFailed && store.lastOk !== null && store.version > 0;
  if (current) vouchedAt.set(store, now);
  const since = Math.max(store.lastOk ?? 0, store.live === "open" ? (vouchedAt.get(store) ?? 0) : 0), unread = store.version > 0 && store.unread();
  let line = { text: "", tone: "" };
  if (store.offline || store.denied) line = { text: W.offline, tone: "is-red" };
  else if (!unread) {
    if (store.lastOk === null || store.version === 0) line = { text: W.loading, tone: "" };
    // A stream that was never open has nothing late yet (lina-app#172, lina-app#199, lina-app#187).
    else if (store.live === "connecting" && !store.catchingUp) line = { text: !wide && now - store.lastOk < LIVE_SETTLE_MS / 1000 ? "" : W.connecting, tone: "" };
    else if (!current) line = { text: store.live === "down" || now - since > STALE_AFTER_S ? W.stale : W.fresh(Math.max(0, Math.floor(now - since))), tone: "" };
  }
  const failed = !store.offline && model.errors.length > 0, again = failed && (unread || store.ensuredFailed() || store.status("notices") === "failed");
  return (
    <span class="freshness" data-testid="freshness" data-quiet={line.text || failed ? undefined : ""} style={again ? { display: "flex", alignItems: "baseline", justifyContent: wide ? "flex-start" : "center", minWidth: 0 } : undefined}>
      <span class={line.tone} data-testid="freshness-line">{line.text}</span>
      {failed ? <span class="is-orange" data-testid="read-failed" style={again ? { overflow: "hidden", textOverflow: "ellipsis", minWidth: 0 } : undefined}>{`${line.text ? SEP : ""}${W.readFailed()}`}</span> : null}
      {again ? <button type="button" class="text-button" style={{ flex: "none" }} onClick={() => void store.readFailed()} data-testid="read-again">{W.retry}</button> : null}
    </span>
  );
}

export function pushHref(model: Model, request: OpenRequest): string {
  if (!WORK_ONLY) { const a = chatHolding(model, request.target); return href(a ? { name: "talk", id: a } : { name: "talks" }); }
  if (request.kind === "reply") { const item = model.items.get(request.target); return item ? href({ name: item.kind === "goal" ? "goal" : "item", id: request.target }) : href({ name: "todos" }); }
  if (request.kind === "ask" || request.kind === "blocked" || request.kind === "question" || isHiddenInWork(parse(request.hash, false).name)) return href({ name: "todos" });
  return request.hash;
}

function takeOpened(): string {
  const url = new URL(window.location.href), tag = url.searchParams.get("open");
  if (tag === null) return "";
  url.searchParams.delete("open");
  if (!WORK_ONLY) url.hash = href({ name: "talks" });
  window.history.replaceState(WORK_ONLY ? window.history.state : null, "", `${url.pathname}${url.search}${url.hash}`);
  const [kind, ...rest] = tag.split(":");
  return (kind === "blocked" || kind === "todo" ? rest : rest.slice(0, -1)).join(":");
}

export function Toast() {
  const actions = useActions(), toast = actions.toast;
  return (
    <div class="toast-slot" aria-live="polite">
      {toast ? <div class="toast" role="status" data-testid="toast" key={toast.id}><span>{toast.text}</span>{toast.onUndo ? <button type="button" class="toast-undo" onClick={() => actions.undoToast()}>{W.undo}</button> : null}</div> : null}
    </div>
  );
}

function MenuButton({ current }: { current?: Route }) {
  const [open, setOpen] = useState(false), ref = useRef<HTMLDivElement>(null);
  useDismiss(open, () => setOpen(false), { ref });
  return (
    <div class="menu" ref={ref}>
      <button type="button" class="tool menu-button" aria-label={W.sidebar} aria-expanded={open} aria-haspopup="dialog" onClick={() => setOpen(!open)} data-testid="menu"><MenuIcon /></button>
      {open ? <><div class="sheet-scrim" aria-hidden="true" onClick={() => setOpen(false)} /><div class="popover menu-sheet" role="dialog" aria-label={W.sidebar} data-testid="menu-sheet" onClick={(e) => { if ((e.target as Element).closest("a")) setOpen(false); }}><Sidebar current={current} /></div></> : null}
    </div>
  );
}

const ToolbarName = ({ title }: { title: string }) => <h1 class={title === (WORK_ONLY ? W.tabWork : W.talk) ? "visually-hidden" : "toolbar-name"} data-testid="screen-title">{title}</h1>;

function lastListIn(stack: readonly string[], tab: Tab): Route | null {
  for (let i = stack.length - 2; i >= 0; i -= 1) { const r = parse(stack[i]); if (isList(r) && tabOf(r) === tab) return r; }
  return null;
}
function parentOf(route: Route, stack: readonly string[], root: Route): Route {
  if (stack.length > 1) return parse(stack[stack.length - 2]);
  if (route.name === "todos" && route.panel) return { name: "todos" };
  return isList(route) ? root : route.name === "setting" ? settingParent(route.page) : defaultListFor(route);
}

type Pane = RefObject<HTMLElement | null>;
type Panes = { list?: Pane; detail?: Pane; main?: Pane };
function useScrollKeeping(panes: Panes, keys: Record<keyof Panes, string>, saved: Readonly<Record<string, number>>) {
  const previous = useRef<Record<string, string>>({}), paneNames = ["list", "detail", "main"] as const;
  onSaveScroll(() => {
    const scroll: Record<string, number> = {};
    for (const n of paneNames) if (panes[n]?.current) scroll[n] = panes[n]!.current!.scrollTop;
    return scroll;
  });
  useLayoutEffect(() => {
    for (const n of paneNames) {
      const p = panes[n]?.current;
      if (!p) continue;
      if (saved[n] !== undefined) p.scrollTop = saved[n]; else if (previous.current[n] !== keys[n]) p.scrollTop = 0;
    }
    previous.current = { ...keys };
  }, [keys.list, keys.detail, keys.main]);
}

function WideFrame({ route, tab, title, titleNode, tools, panesRef, panesClass, panesStyle, children, after }: { route: Route; tab?: string; title?: ComponentChildren; titleNode?: ComponentChildren; tools?: ComponentChildren; panesRef?: RefObject<HTMLDivElement | null>; panesClass: string; panesStyle?: Record<string, string>; children: ComponentChildren; after?: ComponentChildren }) {
  return (
    <div class={`split${tab === "talk" ? " is-talk" : ""}`} data-layout="wide" data-tab={tab} data-lina-mode={WORK_ONLY ? "work" : "full"}>
      <aside class="sidebar"><Sidebar current={route} /></aside>
      <div class="content">
        <header class="toolbar"><div class="toolbar-title">{titleNode ?? <ToolbarName title={String(title ?? "")} />}<Freshness /></div><div class="toolbar-tools"><InstallLabel />{tools}</div></header>
        <div class={panesClass} data-testid="panes" ref={panesRef} style={panesStyle}>{children}</div>
      </div>
      {after}
    </div>
  );
}

function TalkShell({ route }: { route: Route }) {
  const { model, store } = useApp(), side = useSideNav(), agent = route.name === "talk" ? route.id : null, panes = useRef<HTMLDivElement>(null), inspector = useInspectorWidth(panes);
  const open = agent !== null && side.stackOf(agent).length > 0, drag = useSheetDrag(() => agent !== null && side.close(agent), open && !inspector.fits && agent ? agent : ""), title = titleOf(route, model, store);
  return (
    <WideFrame route={route} tab="talk" titleNode={agent ? <TalkHead agent={agent} /> : <ToolbarName title={title} />} tools={agent ? <TalkPanelButton agent={agent} /> : null} panesRef={panes} panesClass="talk-panes" panesStyle={open && inspector.fits ? { "--inspector": `${inspector.width}px` } : undefined} after={agent && open && !inspector.fits ? <SidePanel agent={agent} form="sheet" drag={drag} /> : null}>
      <section class="pane talk-pane" aria-label={title}>{agent ? <AgentTalk key={agent} agent={agent} card={route.name === "talk" ? route.card : undefined} /> : <NoChat />}</section>
      {agent && open && inspector.fits ? <SidePanel agent={agent} form="aside" handle={inspector.handle} /> : null}
    </WideFrame>
  );
}

function WideShell({ route, stack, scroll }: { route: Route; stack: readonly string[]; scroll: Readonly<Record<string, number>> }) {
  const { model, store } = useApp(), frame = isFrame(route) ? route : null, base = baseOf(route, stack), tab = tabOf(base);
  const listRoute: Route = base.name === "home" ? { name: "todos" } : isList(base) ? base : (lastListIn(stack, tab) ?? defaultListFor(base));
  const detailRoute = frame ?? (isList(route) || route.name === "home" ? null : route), panel = !frame && listRoute.name === "todos" ? (listRoute.panel ?? null) : null;
  const listRef = useRef<HTMLElement>(null), detailRef = useRef<HTMLElement>(null);
  useScrollKeeping({ list: listRef, detail: detailRef }, { list: listRoute.name === "todos" ? href({ name: "todos" }) : href(listRoute), detail: detailRoute ? href(detailRoute) : panel ? href(listRoute) : "", main: "" }, scroll);
  return (
    <WideFrame route={listRoute} title={titleOf(listRoute, model, store)} tools={WORK_ONLY ? <Bell /> : null} panesClass={detailRoute ? "panes" : panel ? "talk-panes" : "panes is-folded"}>
      <section class="pane list-pane" ref={listRef} aria-label={titleOf(listRoute, model, store)}><Screen route={listRoute} /></section>
      {detailRoute ? (
        <section class="pane detail-pane" ref={detailRef} aria-label={titleOf(detailRoute, model, store)} data-testid="detail-pane">
          {frame ? <div class="detail-frame" data-testid="detail-frame" data-frame="panel"><Screen key={href(frame)} route={frame} /></div> : <Screen route={detailRoute} />}
        </section>
      ) : panel ? (
        <aside class="pane card-pane detail-pane todo-panel" aria-label={titleOf(panel.kind === "chat" ? { name: "talk", id: panel.agent } : { name: "goal", id: panel.id }, model, store)} data-testid="todo-panel">
          <TodoPanelHead panel={panel} /><section class="todo-panel-body" ref={detailRef}><TodoPanelBody panel={panel} /></section>
        </aside>
      ) : null}
    </WideFrame>
  );
}

function PhoneShell({ route, stack, scroll }: { route: Route; stack: readonly string[]; scroll: Readonly<Record<string, number>> }) {
  const { model, store } = useApp(), side = useSideNav(), mainRef = useRef<HTMLElement>(null), sheetRef = useRef<HTMLDivElement>(null);
  const sheet = isFrame(route) ? route : null, screen = baseOf(route, stack), below = stack.slice(0, sheet ? -1 : stack.length);
  while (sheet && below.length && isFrame(parse(below[below.length - 1]))) below.splice(-1);
  useScrollKeeping({ main: mainRef, detail: sheetRef }, { list: "", detail: sheet ? href(sheet) : "", main: href(screen.name === "talk" ? { name: "talk", id: screen.id } : screen) }, scroll);
  const parent = parentOf(screen, below.length ? below : [href(screen)], WORK_ONLY ? { name: "todos" } : { name: "talks" });
  const isRoot = WORK_ONLY ? screen.name === "todos" && !screen.panel : screen.name === "talks", large = isRoot || isList(screen), chatList = !WORK_ONLY && screen.name === "talks";
  const talkAgent = !sheet && screen.name === "talk" ? screen.id : null, sideOpen = talkAgent !== null && side.stackOf(talkAgent).length > 0, panel = !sheet && screen.name === "todos" ? (screen.panel ?? null) : null;
  const toList = (steps: number) => { const entry = stack[stack.length - 1 - steps]; if (entry !== undefined && parse(entry).name === "talks") { if (steps === 1) back(); else window.history.go(-steps); } else navigate({ name: "talks" }, { replace: true, direction: "pop" }); };
  const goBack = () => { if (talkAgent !== null) return sideOpen ? side.close(talkAgent) : toList(1); if (stack.length > 1) back(); else navigate(sheet ? screen : parent, { replace: true, direction: sheet ? "none" : "pop" }); };
  const drag = useSheetDrag(goBack, sheet?.name === "report" ? sheet.id : ""), sideDrag = useSheetDrag(() => talkAgent !== null && side.close(talkAgent), sideOpen && talkAgent ? talkAgent : "");
  const current = useRef({ isRoot: isRoot && !sheet, goBack, sheet: Boolean(sheet), talk: talkAgent });
  current.current = { isRoot: isRoot && !sheet, goBack, sheet: Boolean(sheet), talk: talkAgent };
  useLayoutEffect(() => {
    const slide = slideMotion();
    onStackMotion((direction, apply) => { const next = parse(window.location.hash), same = current.current.talk !== null && next.name === "talk" && next.id === current.current.talk; return current.current.sheet || isFrame(next) || same ? void apply() : slide(direction, apply); });
    const unbind = bindSwipeBack({ standalone: () => isStandalone(), atRoot: () => current.current.isRoot, busy: () => stackBusy(), onBack: () => current.current.goBack() });
    return () => { onStackMotion(null); unbind(); };
  }, []);
  const reportDrag = sheet?.name === "report" ? drag : null;
  return (
    <div class="stack" data-layout="phone" data-lina-mode={WORK_ONLY ? "work" : "full"} data-side={sideOpen ? sideDrag.height : undefined}>
      {!chatList && (
        <header class={talkAgent || panel ? "navbar is-talk" : "navbar"}>
          {panel ? <TodoPanelHead panel={panel} bar />
            : talkAgent ? <><button type="button" class="tool chat-back" aria-label={W.back} onClick={() => toList(sideOpen ? 2 : 1)} data-testid="chat-back"><BackIcon /></button><TalkHead agent={talkAgent} /></>
            : isRoot && !sheet ? <MenuButton current={WORK_ONLY ? undefined : screen} />
            : <button type="button" class="back" onClick={goBack} data-testid="back"><BackIcon /><span class="one-line">{titleOf(sheet ? screen : parent, model, store)}</span></button>}
          <div class="toolbar-tools"><InstallLabel />{talkAgent ? <TalkPanelButton agent={talkAgent} /> : null}{WORK_ONLY ? <Bell /> : null}</div>
        </header>
      )}
      <main class="phone-main" ref={mainRef}>
        {large && !panel ? <h1 class={isRoot ? "visually-hidden" : "large-title"} data-testid="screen-title">{titleOf(screen, model, store)}</h1> : null}
        {panel ? <TodoPanelBody panel={panel} /> : chatList ? <AppSidebar current={screen} /> : <Screen route={screen} />}
      </main>
      <footer class="bottombar"><span /><Freshness /><span /></footer>
      {sheet ? (
        <>
          <div class="detail-scrim" aria-hidden="true" onClick={goBack} />
          <section class={reportDrag ? "detail-sheet is-report" : "detail-sheet"} role="dialog" aria-modal="true" aria-label={titleOf(sheet, model, store)} data-testid="detail-frame" data-frame="sheet" data-height={reportDrag ? reportDrag.height : undefined} style={reportDrag && reportDrag.offset > 0 ? { transform: `translateY(${reportDrag.offset}px)`, transition: "none" } : undefined}>
            <div class="detail-sheet-bar" {...(reportDrag ? reportDrag.bar : {})} data-testid={reportDrag ? "report-sheet-bar" : undefined}><span class="detail-sheet-grabber" aria-hidden="true" /><button type="button" class="text-button" onClick={goBack} data-testid="frame-close">{W.close}</button></div>
            <div class="detail-sheet-body" ref={sheetRef}><Screen key={href(sheet)} route={sheet} /></div>
          </section>
        </>
      ) : null}
      {talkAgent && sideOpen ? <SidePanel agent={talkAgent} form="sheet" drag={sideDrag} /> : null}
    </div>
  );
}

export function App({ store, pushHost, label = null }: { store: Store; pushHost?: PushHost; label?: AppLabel | null }) {
  const host = useMemo(() => pushHost ?? browserPushHost(), []), version = useStore(store), tick = useClock(), now = Math.max(tick, nowSeconds()), wide = useWide();
  const opened = useRef<string | null>(null);
  opened.current ??= takeOpened();
  const nav = useNav(), minute = Math.floor(now / 60), actions = useActionsFor(store, (m) => host.close(m)), settingsEdits = useSettingsEditsFor(store, actions), [seen, setSeen] = useState(readSeen);
  const shown = nav.route.name === "talk" ? nav.route.id : nav.route.name === "todos" && nav.route.panel?.kind === "chat" ? nav.route.panel.agent : null;
  const shownAt = (shown ? store.get("agents")?.agents.find((e) => e.id === shown)?.last_message_at : undefined) ?? null;
  const [drawn, setDrawn] = useState<string | null>(null), screenChat = useRef(shown);
  screenChat.current = shown;
  const drew = useCallback((agent: string) => { if (agent === screenChat.current) setDrawn(agent); }, []);
  useEffect(() => setDrawn(null), [shown]);
  useEffect(() => { const next = nextSeen(seen, shown, shownAt, drawn === shown); if (next !== seen) { writeSeen(next); setSeen(next); } }, [shown, shownAt, seen, drawn]);
  const model = useMemo(() => buildModel({ ...store.input(), pending: actions.pending(), seen: shown && shownAt !== null ? new Map(seen).set(shown, shownAt) : seen }, now), [version, minute, actions.version, seen, shown, shownAt]);
  const latest = useRef(model);
  latest.current = model;
  const push = usePushFor(store.source, host, store.painted, (req) => navigate(pushHref(latest.current, req))), notices = store.get("notices")?.notices;
  useEffect(() => push.tell(notices), [notices]);
  const [kept, setKept] = useState<string | null>(() => (store.source instanceof HttpSource ? readToken() : null)), entry = store.source instanceof HttpSource && (kept === null || store.denied);
  useLayoutEffect(() => (entry ? undefined : startLive(store)), [store, entry]);
  useLayoutEffect(() => { if (!entry) store.want(wantsFor(nav.route, store)); }, [nav.hash, version, entry]);
  useEffect(() => { if (nav.route.name !== "settings" && nav.route.name !== "setting") settingsEdits.editRules(false); }, [nav.route.name]);
  useEffect(() => { if (!entry && push.state === "unknown") void push.start(); }, [entry, push]);
  const first = firstChat(model, store.get("settings")?.lina_agent), settingsPending = store.status("settings") === "pending";
  useEffect(() => {
    if (WORK_ONLY || nav.route.name !== "talks" || !first || settingsPending || (!wide && !opened.current)) return;
    const holding = chatHolding(model, opened.current ?? "");
    if (opened.current && !holding && store.catchingUp) return;
    opened.current = "";
    const agent = holding ?? (wide ? first : null);
    if (agent) navigate({ name: "talk", id: agent }, { replace: true });
  }, [nav.hash, first, settingsPending, version, wide]);
  const base = baseOf(nav.route, nav.state.stack), stood = useRef<{ base: string; hash: string } | null>(null);
  if (isFrame(nav.route)) stood.current = { base: href(base), hash: nav.hash };
  else if (stood.current && stood.current.base !== nav.hash) stood.current = null;
  const selected = isFrame(nav.route) ? nav.hash : (stood.current?.hash ?? (isList(nav.route) ? null : nav.hash));
  const forgetDevice = store.source instanceof HttpSource ? () => { forgetToken(); setKept(null); } : null;
  const context: AppContext = { model, store, now, wide, selected, label, forgetDevice }, sideNav = useSideNavFor(nav.route, nav.state.stack);
  if (entry) return <TokenEntry store={store} onKept={setKept} />;
  return (
    <Ctx.Provider value={context}><ActionsCtx.Provider value={actions}><PushCtx.Provider value={push}><SettingsCtx.Provider value={settingsEdits}><SideNavCtx.Provider value={sideNav}><SeenCtx.Provider value={drew}>
      {wide && !WORK_ONLY && tabOf(base) === "talk" && !isFrame(nav.route) ? <TalkShell route={nav.route} /> : wide ? <WideShell route={nav.route} stack={nav.state.stack} scroll={nav.state.scroll} /> : <PhoneShell route={nav.route} stack={nav.state.stack} scroll={nav.state.scroll} />}
    </SeenCtx.Provider></SideNavCtx.Provider><Toast />{WORK_ONLY ? null : <RollbackSheet />}</SettingsCtx.Provider></PushCtx.Provider></ActionsCtx.Provider></Ctx.Provider>
  );
}
