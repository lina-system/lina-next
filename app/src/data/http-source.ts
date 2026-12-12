import {
  agentTalkPath, agentTalkStopPath, answerPath, BOARD_BASE, CLIENT_HEADER, accessPath, ACCESS_ALLOW_PATH, ACCESS_REVOKE_PATH, deskFilePath, VIEW_EDIT_PATH, viewPath, VIEWS_PATH, EVENTS_PATH, EVENTS_TICKET_PATH, ITEMS_PATH,
  noticeReadPath, NOTICES_READ_PATH, PUSH_KEY_PATH, PUSH_REMOVE_PATH, PUSH_SUBSCRIPTIONS_PATH, reopenPath, reportImagePath,
  routePath, runFilePath, SETTINGS_PATH, SETTINGS_ROLLBACK_PATH, talkImagePath, talkPath, talkReferencesPath, titlePath,
  type AgentTalkEvent, type AgentTalkHistory, type Answer, type ChangeMessage, type ClientName, type DeviceAsk, type EventsTicket, type Item,
  type Items, type NewItem, type NewTitle, type NodeInvite, type Notice, type NoticeUnread, type PushKey, type PushRemoveRequest,
  type PushRemoveResult, type PushSubscriptionRequest, type PushSubscriptionResult, type RouteName, type Routes,
  type SettingsPatch, type SettingsWritten, type TalkReferences, type TalkRequest,
} from "../api/client";
import { pointerSize } from "../model/desk";
import type { DeskViewConflictBody, DeskViewSavedBody } from "../api/client";
import type { AccessCan, AccessRead, AccessRefusal, AccessWrite, Allowed } from "../views/access-model";
import type { DeskRef, ViewEdit, ViewEditResult, ViewList, ViewOpen, ViewRead, ViewRecord, ViewSummary } from "../views/view-model";
import { nowSeconds, type ChangeHandlers, type ChangeSocket, type DeskFile, type ReadResult, type ReportImage, type Source, type TalkResult, type WriteResult } from "./source";
import { readSse } from "./sse";
import { headerToken, readToken } from "./token";

export async function* talkEvents<E = AgentTalkEvent>(body: ReadableStream<Uint8Array>): AsyncGenerator<E> {
  for await (const frame of readSse(body)) yield { event: frame.event, data: JSON.parse(frame.data) } as E;
}
declare global { interface Window { __LINA_APP_LABEL__?: unknown; } }
export interface AppLabel { readonly text: string; readonly kind: "real" | "test" | null; }
const LABEL_MAX = 20;
export function bootstrapLabel(host: Partial<Window> = window): AppLabel | null {
  const value = host.__LINA_APP_LABEL__;
  if (typeof value !== "object" || value === null) return null;
  const { text, kind } = value as { text?: unknown; kind?: unknown };
  if (typeof text !== "string") return null;
  const trimmed = text.trim(), length = [...trimmed].length;
  return length < 1 || length > LABEL_MAX ? null : { text: trimmed, kind: kind === "real" || kind === "test" ? kind : null };
}
export interface HttpOptions { readonly fetch?: typeof fetch; readonly token?: () => string | null; readonly webSocket?: new (url: string) => WebSocket; readonly location?: Pick<Location, "href">; }
export function eventsUrl(href: string, ticket: string, since: string | null): string {
  const url = new URL(EVENTS_PATH, href);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:"; url.hash = ""; url.search = "";
  url.searchParams.set("ticket", ticket);
  if (since) url.searchParams.set("since", since);
  return url.toString();
}
const REFUSED_CODES: ReadonlySet<number> = new Set([1008, 4401, 4403]), NOT_THE_READ: WriteResult<never> = { ok: false, status: 412, detail: null };

export class HttpSource implements Source {
  private readonly etags = new Map<string, string>();
  private readonly fetchImpl: typeof fetch;
  private readonly token: () => string | null;
  private readonly webSocket: (url: string) => WebSocket;
  private readonly href: () => string;

  /** `client` is the one name this build sends as `X-Lina-Client` on the requests the core asks it for. */
  constructor(private readonly client: ClientName, options: HttpOptions = {}) {
    this.fetchImpl = options.fetch ?? ((input, init) => fetch(input, init));
    this.token = options.token ?? (() => readToken());
    const Socket = options.webSocket;
    this.webSocket = Socket ? (url) => new Socket(url) : (url) => new WebSocket(url);
    this.href = () => (options.location ?? window.location).href;
  }

  changes(since: string | null, handlers: ChangeHandlers): ChangeSocket {
    let ended = false, socket: WebSocket | undefined;
    const end = (refused: boolean) => { if (!ended) { ended = true; handlers.closed(refused); } };
    void (async () => {
      const result = await this.post<EventsTicket>(EVENTS_TICKET_PATH, undefined);
      if (ended) return;
      if (!result.ok) return end(result.status === 401 || result.status === 403);
      const ticket = result.data.ticket;
      if (typeof ticket !== "string" || !ticket) return end(false);
      let connected: WebSocket;
      try { connected = this.webSocket(eventsUrl(this.href(), ticket, since)); } catch { queueMicrotask(() => end(false)); return; }
      socket = connected;
      connected.onmessage = (event: MessageEvent) => { if (!ended) try { handlers.message(JSON.parse(String(event.data)) as ChangeMessage); } catch { connected.close(); end(false); } };
      connected.onerror = () => connected.close();
      connected.onclose = (event: CloseEvent) => end(REFUSED_CODES.has(event.code));
    })();
    return { close: () => { ended = true; socket?.close(); } };
  }

  read = <N extends RouteName>(name: N, id?: string): Promise<ReadResult<Routes[N]>> => this.get(routePath(name, id));
  private withToken(headers: Record<string, string>): Record<string, string> | null {
    const token = this.token();
    if (!token) return headers;
    if (!headerToken(token)) return null;
    headers["X-Lina-Token"] = token;
    return headers;
  }
  private async loadImage(path: string, signal?: AbortSignal): Promise<ReportImage> {
    const headers = this.withToken({ Accept: "image/*" });
    if (!headers) return { ok: false, status: 401 };
    let response: Response;
    try { response = await this.fetchImpl(path, { headers, credentials: "same-origin", signal }); } catch { return { ok: false, status: 0 }; }
    if (!response.ok || !(response.headers.get("Content-Type") ?? "").startsWith("image/")) return { ok: false, status: response.ok ? 401 : response.status };
    try { const url = URL.createObjectURL(await response.blob()); return { ok: true, url, release: () => URL.revokeObjectURL(url) }; } catch { return { ok: false, status: 0 }; }
  }

  reportImage = (id: string, position: number, signal?: AbortSignal) => this.loadImage(reportImagePath(id, position), signal);
  talkImage = (agent: string, message: string, position: number, signal?: AbortSignal) => this.loadImage(talkImagePath(agent, message, position), signal);
  picture = (path: string, signal?: AbortSignal) => this.loadImage(path, signal);
  deskFile = (repo: string, path: string) => this.file(deskFilePath(repo, path));
  runFile = (run: string, name: string) => this.file(runFilePath(run, name));

  // Views (#26 contract v0.1): opened by an id that survives moves; every write is one edit over the version shown.
  async views(): Promise<ViewList> {
    const r = await this.get<{ views: readonly ViewSummary[] }>(VIEWS_PATH, undefined, false);
    return r.kind === "data" ? { ok: true, views: r.data.views } : { ok: false, status: r.kind === "failed" && r.denied ? 403 : r.kind === "missing" ? 404 : 0 };
  }
  async openView(id: string): Promise<ViewOpen> {
    const r = await this.get<ViewRead>(viewPath(id), undefined, false);
    if (r.kind === "data") return { ok: true, view: r.data };
    return { ok: false, code: r.kind === "missing" ? "unknown_view" : r.kind === "failed" && r.denied ? "not_allowed" : "failed" };
  }
  async editView(edit: ViewEdit): Promise<ViewEditResult> {
    const res = await this.request(VIEW_EDIT_PATH, { method: "POST", accept: "application/json", body: edit });
    if ("err" in res) return { ok: false, code: "failed" };
    let json: unknown = null;
    try { json = await res.response.json(); } catch { json = null; }
    const body = (json ?? {}) as Partial<DeskViewSavedBody> & Partial<Omit<DeskViewConflictBody, "error">> & { error?: { code?: string } };
    if (res.response.ok && typeof body.version === "string") return { ok: true, version: body.version, record: (body.record ?? null) as ViewRecord | null };
    const code = body.error?.code === "not_owner_device" ? "not_allowed" : body.error?.code;
    const known = code === "conflict" || code === "source_missing" || code === "not_allowed" || code === "unsupported" || code === "invalid_edit" || code === "unknown_view";
    return { ok: false, code: known ? code : "failed", ...(body.source ? { source: body.source } : {}), ...(body.current ? { current: body.current as { version: string; records: ViewRecord[] } } : {}) };
  }

  // Access to one Desk file (#26, docs/api/permissions.yaml): read with the session, written from an owner device alone.
  async deskAccess(file: DeskRef): Promise<AccessRead> {
    const r = await this.get<{ file: string; agents: readonly Allowed[] }>(accessPath(file.repo, file.path), undefined, false);
    return r.kind === "data" ? { ok: true, file: r.data.file, agents: r.data.agents } : { ok: false, code: r.kind === "missing" ? "unknown_file" : "failed" };
  }
  allowAccess = (file: DeskRef, shown: string, agent: string, can: AccessCan) => this.accessWrite(ACCESS_ALLOW_PATH, { repo: file.repo, path: file.path, file: shown, agent, can });
  revokeAccess = (file: DeskRef, agent: string) => this.accessWrite(ACCESS_REVOKE_PATH, { repo: file.repo, path: file.path, agent });
  private async accessWrite(path: string, body: unknown): Promise<AccessWrite> {
    const r = await this.post<unknown>(path, body);
    if (r.ok) return { ok: true };
    const known: readonly AccessRefusal[] = ["not_owner_device", "unknown_repo", "unknown_file", "unknown_agent", "invalid_access", "file_replaced"];
    return { ok: false, code: known.find((c) => c === r.code) ?? "failed" };
  }

  private async file(address: string): Promise<DeskFile> {
    const headers = this.withToken({});
    if (!headers) return { ok: false, status: 401 };
    try {
      const response = await this.fetchImpl(address, { headers, credentials: "same-origin" });
      if (!response.ok) return { ok: false, status: response.status };
      if ((response.headers.get("Content-Type") ?? "").startsWith("application/vnd.lina.large-file+json")) {
        const { size, url } = (await response.json()) as { size: number; url: string };
        return { ok: true, kind: "large", size, url };
      }
      const blob = await response.blob(), size = pointerSize(new Uint8Array(await blob.slice(0, 129).arrayBuffer()));
      return size === null ? { ok: true, kind: "bytes", size: blob.size, blob } : { ok: true, kind: "large", size, url: null };
    } catch { return { ok: false, status: 0 }; }
  }

  pushKey = () => this.get<PushKey>(PUSH_KEY_PATH);
  savePushSubscription = (body: PushSubscriptionRequest) => this.post<PushSubscriptionResult>(PUSH_SUBSCRIPTIONS_PATH, body);
  removePushSubscription = (body: PushRemoveRequest) => this.post<PushRemoveResult>(PUSH_REMOVE_PATH, body);

  private async get<T>(url: string, signal?: AbortSignal, tagged = true): Promise<ReadResult<T>> {
    const headers = this.withToken({ Accept: "application/json" });
    if (!headers) return { kind: "failed", offline: false, at: nowSeconds(), denied: true };
    const etag = tagged ? this.etags.get(url) : undefined;
    if (etag) headers["If-None-Match"] = etag;
    let response: Response;
    try { response = await this.fetchImpl(url, { headers, credentials: "same-origin", signal }); } catch { return { kind: "failed", offline: true, at: nowSeconds() }; }
    const at = nowSeconds();
    if (response.status === 304) return { kind: "unchanged", at };
    if (response.status === 404 || response.status === 405) return { kind: "missing", at };
    if (response.status === 401 || response.status === 403) return { kind: "failed", offline: false, at, denied: true };
    if (!response.ok) return { kind: "failed", offline: false, at };
    try { const data = (await response.json()) as T, tag = response.headers.get("ETag"); if (tag && tagged) this.etags.set(url, tag); return { kind: "data", data, at }; }
    catch { return { kind: "failed", offline: false, at }; }
  }

  addItem = (body: NewItem) => this.post<Item>(ITEMS_PATH, body, { client: true });
  answer = (id: string, body: Answer) => this.post<Items>(answerPath(id), body, { client: true });
  reopen = (id: string) => this.post<Item>(reopenPath(id), {});
  rename = (id: string, body: NewTitle) => this.post<Item>(titlePath(id), body, { client: true });
  markNoticeRead = (id: string) => this.post<Notice>(noticeReadPath(id), undefined);
  markNoticesRead = (through: string) => this.post<NoticeUnread>(NOTICES_READ_PATH, { through });
  talk = (id: string, body: TalkRequest, signal?: AbortSignal) => this.turn<AgentTalkEvent>(talkPath(id), body, signal);
  agentTalk = (agent: string, body: TalkRequest, signal?: AbortSignal) => this.turn<AgentTalkEvent>(agentTalkPath(agent), body, signal);
  itemTalkHistory = (id: string) => this.freshGet<AgentTalkHistory>(talkPath(id));
  agentTalkHistory = (agent: string) => this.freshGet<AgentTalkHistory>(agentTalkPath(agent));
  // Each @ query is its own address and is never cached: a 304 would carry no list.
  talkReferences = (agent: string, q: string, signal?: AbortSignal) => this.get<TalkReferences>(talkReferencesPath(agent, q), signal, false);
  signInDevice = (name: string, tool: string) => this.post<DeviceAsk>(`${BOARD_BASE}/nodes/${encodeURIComponent(name)}/sign-in`, { tool });
  inviteNode = (name: string) => this.post<NodeInvite>(`${BOARD_BASE}/nodes/invites`, { name });
  private freshGet<T>(url: string): Promise<ReadResult<T>> { this.etags.delete(url); return this.get<T>(url); }

  async stopAgentTalk(agent: string): Promise<WriteResult<null>> {
    const res = await this.request(agentTalkStopPath(agent), { method: "POST", accept: "application/json", keepalive: true });
    if ("err" in res) return res.err;
    if (res.response.status === 204) return { ok: true, data: null };
    return { ok: false, status: res.response.ok ? 0 : res.response.status, detail: (await readJsonError(res.response)).detail };
  }
  private async turn<E>(path: string, body: TalkRequest, signal?: AbortSignal): Promise<TalkResult<E>> {
    const res = await this.request(path, { method: "POST", accept: "text/event-stream", body, signal, client: true });
    if ("err" in res) return { ok: false, status: res.err.status, code: null };
    if (res.response.ok && res.response.body) return { ok: true, events: talkEvents<E>(res.response.body) };
    const { code, detail } = await readJsonError(res.response);
    return { ok: false, status: res.response.ok ? 0 : res.response.status, code, message: detail };
  }
  patchSettings(patch: SettingsPatch, revision: string): Promise<WriteResult<SettingsWritten>> {
    return this.withSettingsTag(revision, (ifMatch) => this.post(SETTINGS_PATH, patch, { method: "PATCH", contentType: "application/merge-patch+json", ifMatch }));
  }
  rollbackSettings(revision: string): Promise<WriteResult<SettingsWritten>> {
    return this.withSettingsTag(revision, (ifMatch) => this.post(SETTINGS_ROLLBACK_PATH, undefined, { ifMatch }));
  }
  private withSettingsTag(revision: string, send: (ifMatch: string | undefined) => Promise<WriteResult<SettingsWritten>>): Promise<WriteResult<SettingsWritten>> {
    const tag = this.etags.get(SETTINGS_PATH), named = tag?.match(/^(?:W\/)?"(r\d+)-/)?.[1];
    return named === undefined || named === revision ? send(tag) : Promise.resolve(NOT_THE_READ);
  }
  private async request(path: string, opt: { method: "POST" | "PATCH"; accept: string; body?: unknown; contentType?: string; ifMatch?: string; signal?: AbortSignal; keepalive?: boolean; client?: boolean }): Promise<{ response: Response } | { err: Extract<WriteResult<never>, { ok: false }> }> {
    const base: Record<string, string> = { Accept: opt.accept };
    if (opt.body !== undefined) base["Content-Type"] = opt.contentType ?? "application/json";
    if (opt.ifMatch) base["If-Match"] = opt.ifMatch;
    if (opt.client) base[CLIENT_HEADER] = this.client;
    const headers = this.withToken(base);
    if (!headers) return { err: { ok: false, status: 401, detail: null } };
    try { return { response: await this.fetchImpl(path, { method: opt.method, headers, body: opt.body === undefined ? undefined : JSON.stringify(opt.body), credentials: "same-origin", signal: opt.signal, keepalive: opt.keepalive }) }; }
    catch { return { err: { ok: false, status: 0, detail: null } }; }
  }
  private async post<T>(path: string, body: unknown, options: { method?: "POST" | "PATCH"; contentType?: string; ifMatch?: string; client?: boolean } = {}): Promise<WriteResult<T>> {
    const res = await this.request(path, { method: options.method ?? "POST", accept: "application/json", body, contentType: options.contentType, ifMatch: options.ifMatch, keepalive: true, client: options.client });
    if ("err" in res) return res.err;
    const { json, code, detail } = await readJsonError(res.response);
    return res.response.ok && json !== null ? { ok: true, data: json as T } : { ok: false, status: res.response.ok ? 0 : res.response.status, detail, code };
  }
}

async function readJsonError(response: Response): Promise<{ json: unknown; code: string | null; detail: string | null }> {
  let json: unknown = null;
  try { json = await response.json(); } catch { json = null; }
  const error = typeof json === "object" && json !== null ? (json as { error?: { message?: unknown; code?: unknown } }).error : undefined;
  return { json, detail: typeof error?.message === "string" ? error.message : null, code: typeof error?.code === "string" ? error.code : null };
}
