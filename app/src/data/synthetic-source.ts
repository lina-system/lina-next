import { BOARD_BASE, NOTICE_PAGE, SETTINGS_HISTORY, sentMessageId, talkText, type MessagePart, type TalkPart, type TalkReferences, type AgentTalkEvent, type AgentTalkHistory, type Answer, type ChangeEvent, type ChangeMessage, type DeskTree, type DeviceAsk, type Item, type Items, type NewItem, type NodeInvite, type NewTitle, type Notice, type NoticeUnread, type PushKey, type PushRemoveRequest, type PushRemoveResult, type PushSubscriptionRequest, type PushSubscriptionResult, type RouteName, type Routes, type Settings, type SettingsAuditLine, type SettingsModel, type SettingsPatch, type SettingsWritten, type TalkRequest, type TodoItem } from "../api/client";
import { editedReport, REPORT_IDS, reportImageData, reportMessages, reportOf, SLOW_IMAGE_MS, summaryOf, syntheticReports } from "../fixtures/reports";
import { CARD_IDS, generateScene, machineRow, SYNTHETIC_OWNER, SYNTHETIC_SEED, type Scene, type SettingsVariant } from "../fixtures/synthetic";
import { compareNotices, olderThan } from "../model/notice";
import { mergePatch } from "../model/settings";
import { base64UrlBytes, type PushManagerLike, type PushSubscriptionLike } from "../push";
import { nowSeconds, type AgentTalkResult, type ChangeHandlers, type ChangeSocket, type DeskFile, type ReadResult, type ReportImage, type Source, type WriteResult } from "./source";
import type { AccessCan } from "../views/access-model";
import { sourceFiles, type DeskRef, type ViewEdit, type ViewList } from "../views/view-model";
import { SyntheticAccess } from "./synthetic-access";
import { SyntheticViews, VIEW_EXAMPLE_DATA, VIEW_EXAMPLES } from "./synthetic-views";
import { layoutMessages, layoutRows, longMessages } from "../fixtures/chat-layout";
import { currentSettings, historyView, invalidDetail, modelsView, revisionOf, settingsView, validate, writeRevision } from "./synthetic-settings";

export const SYNTHETIC_CORE_VERSION = "0.0.1-alpha.1+dev.0.synthetic", SETTINGS_WRITER = { principal: SYNTHETIC_OWNER.id, device: "나침반", other: "먹물" } as const;
export const TALK_FRAME_MS = 400, AGENT_REPLY_DELTAS = ["네, 보고 있어요. ", "지금 하는 일을 ", "정리해서 바로 ", "알려 드릴게요."] as const, APP_FIRST_LINE = "[LINA app]";
export const NODE_INVITE_CODE = "k7m2-p9x4", NODE_INVITE_S = 600, NODE_JOIN_MS = 2_500;
export const STREAM_TICK_MS = 300, STREAM_HISTORY = 200, STREAM_DROP_AFTER_MS = 3_000, STREAM_RESYNC_AFTER_MS = 2_000, STREAM_RESTART_AFTER_MS = 3_000, STREAM_TALK_AFTER_MS = 3_000;
export const OTHER_DEVICE_ITEM = "청구서 보내기", OTHER_DEVICE_MESSAGE = "배포 순서는 정해졌어요?";
export const SYNTHETIC_PUSH_KEY = "BPkTOtYKP-jDfBYNqtOrQaKFX_KfJI3EtwD82LPKIPadvD4wW3jXqRXfGTDYvnX9VdTs8mJIRKCvV_80hq2OkUc";

export type SettingsScript = SettingsVariant | "stale" | "race";
export type TalkRefusal = "busy" | "down" | "none";
/** Neither is a refusal: the page gets no answer to its first send, as when a link drops. With `lost` the scene never saw the message; with `arrived` it took the message and answered it in full. */
export type TalkScript = TalkRefusal | "lost" | "arrived";
export type StreamScript = "ok" | "down" | "drop" | "resync" | "token" | "talk";

const NOT_THE_READ: WriteResult<never> = { ok: false, status: 412, detail: null };
const TALK_REFUSED: Record<TalkRefusal, { status: number; code: string | null }> = { busy: { status: 429, code: null }, down: { status: 503, code: "gateway_unreachable" }, none: { status: 409, code: "no_owning_agent" } };
const PUSH_HOSTS = [/(^|\.)push\.apple\.com$/, /^fcm\.googleapis\.com$/, /(^|\.)push\.services\.mozilla\.com$/, /(^|\.)notify\.windows\.com$/];
const closedItem = (row: Item) => row.state === "done" || row.state === "dropped";

function itemsBody(rows: readonly Item[], id?: string): Routes["items"] {
  if (id === undefined) return { items: rows.filter((r) => !closedItem(r)) };
  if (id.startsWith("conversation:")) return { items: rows.filter((r) => r.conversation_id === id.slice("conversation:".length)) };
  return { items: rows.filter(closedItem).sort((a, b) => b.since - a.since).slice(0, Number(id.split(":")[1])) };
}

function noticePage(notices: readonly Notice[], id?: string): { notices: Notice[]; unread: number } | undefined {
  const ordered = [...notices].sort(compareNotices), unread = ordered.filter((n) => !n.read).length;
  if (id === undefined) return { notices: ordered.slice(0, NOTICE_PAGE), unread };
  if (!id.startsWith("before:")) return undefined;
  const cursor = ordered.find((n) => n.id === id.slice("before:".length));
  return cursor ? { notices: ordered.filter((n) => olderThan(n, cursor)).slice(0, NOTICE_PAGE), unread } : undefined;
}

function bodyOf(scene: Scene, name: RouteName, id?: string): unknown {
  const sec = Math.floor(nowSeconds());
  switch (name) {
    case "items": return itemsBody(scene.rows, id);
    case "item": return scene.rows.find((r) => r.id === id);
    case "agents": return scene.agents;
    case "settings": return settingsView(scene.settings, sec);
    case "settingsHistory": return historyView(scene.settings, Number(id ?? SETTINGS_HISTORY.recent), sec);
    case "settingsModels": return modelsView(scene.settings, sec);
    case "devices": return scene.devices;
    case "status": return { version: 1, at: nowSeconds(), core_version: SYNTHETIC_CORE_VERSION, checks: [] };
    case "report": { const [report, version] = (id ?? "").split("@"), found = scene.reports[report]; return found ? reportOf(found, version ? Number(version) : undefined) : undefined; }
    case "reports": return { reports: Object.values(scene.reports).filter((r) => r.summary.item_id === id).map(summaryOf) };
    case "desk": return DESK;
    case "notices": return noticePage(scene.notices, id);
  }
}

const PERSON = { kind: "person", name: "Owner" } as const, AGENT = { kind: "agent", name: "LINA" } as const;
const fileEntry = (path: string, size: number, changed_at: number, changed_by: { kind: "person" | "agent"; name: string }) => ({ path, kind: "file" as const, size, changed_at, changed_by });
const folderEntry = (path: string, changed_at: number, goal?: { id: string; title: string; started_at: number; state: "open" }) => ({ path, kind: "folder" as const, changed_at, ...(goal ? { goal } : {}) });
const DESK: DeskTree = {
  areas: [
    { area: "home", repos: [{ repo: "home", entries: [fileEntry("list.md", 412, 1_796_400_000, PERSON)] }] },
    { area: "studio", repos: [{ repo: "studio", entries: [folderEntry("media", 1_796_300_000), fileEntry("media/session.wav", 48_000_000, 1_796_300_000, PERSON), folderEntry("notes", 1_796_500_000), folderEntry("notes/mix", 1_796_500_000), fileEntry("notes/mix/take-1.txt", 1_204, 1_796_500_000, AGENT), fileEntry("notes/plan.md", 2_310, 1_796_200_000, PERSON), fileEntry("readme.md", 640, 1_796_100_000, PERSON)] }] },
  ],
  inbox: { repo: "inbox", entries: [folderEntry("G1", 1_796_450_000, { id: "G1", title: "릴리스 노트 정리", started_at: 1_796_000_000, state: "open" }), fileEntry("G1/changes.md", 3_120, 1_796_450_000, AGENT), fileEntry("quote.pdf", 86_000, 1_796_350_000, PERSON)] },
};

function syntheticPdf(line: string): string {
  const stream = `BT /F1 20 Tf 72 760 Td (${line}) Tj ET`;
  const objects = ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>", "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>", "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>", `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`];
  let pdf = "%PDF-1.4\n";
  const offsets = objects.map((body, i) => { const at = pdf.length; pdf += `${i + 1} 0 obj\n${body}\nendobj\n`; return at; });
  return `${pdf}xref\n0 ${objects.length + 1}\n0000000000 65535 f \n${offsets.map((at) => `${String(at).padStart(10, "0")} 00000 n \n`).join("")}trailer\n<< /Size ${objects.length + 1} /Root 1 0 R >>\nstartxref\n${pdf.length}\n%%EOF\n`;
}

const VIEW_FILES: ReadonlySet<string> = new Set(Object.values(VIEW_EXAMPLES).flatMap((d) => Object.values(d.sources).flatMap((s) => (s.kind === "files" ? s.files.map((f) => `${f.repo}/${f.path}`) : []))));
const DESK_TEXTS: Readonly<Record<string, readonly [type: string, text: string]>> = {
  "home/list.md": ["text/markdown", "- 우유\n- 전구\n"],
  "studio/notes/plan.md": ["text/markdown", "# 녹음 계획\n\n- 드럼 먼저\n- 보컬은 마지막\n\n| 곡 | 테이크 |\n| --- | ---: |\n| 첫 곡 | 3 |\n| 둘째 곡 | 5 |\n"],
  "studio/notes/mix/take-1.txt": ["text/plain", "take 1\nvocal -3 dB\ndrums +1 dB\n"],
  "studio/readme.md": ["text/markdown", "녹음 파일과 메모.\n"],
  "inbox/G1/changes.md": ["text/markdown", "# 변경 목록\n\n- 검색 속도 개선\n- 결제 오류 문구\n"],
  "inbox/quote.pdf": ["application/pdf", syntheticPdf("Studio quote: 2 days, mix included")],
};

const reportsOf = (scene: Scene) => syntheticReports(scene.now, scene.agents.agents.map((a) => a.id), { item: "k-101" });
export const reportsScene = (scene: Scene): Scene => ({ ...scene, reports: reportsOf(scene) });
const cardsScene = (scene: Scene): Scene => ({ ...scene, reports: { ...scene.reports, [REPORT_IDS.long]: reportsOf(scene)[REPORT_IDS.long] } });

type Msg = AgentTalkHistory["messages"][number];
const userMsg = (id: string, text: string, timestamp: number, ref?: Msg["ref"]): Msg => ({ id, role: "user", content: `${APP_FIRST_LINE}\n${text}`, timestamp, ...(ref ? { ref } : {}) });
// A message the owner sent from this app: the core keeps what was typed (`text`) and the pictures and references in order (`parts`).
const sentMsg = (id: string, text: string, timestamp: number, parts: readonly MessagePart[]): Msg => ({ ...userMsg(id, text, timestamp), text, ...(parts.length ? { parts: [...parts] } : {}) });
const botMsg = (id: string, content: string, timestamp: number, ref?: Msg["ref"]): Msg => ({ id, role: "assistant", content, timestamp, ...(ref ? { ref } : {}) });

function cardMessages(agent: string, at: number): Msg[] {
  const itemCard = (id: string, ts: number) => botMsg(`card-${id}`, "", ts, { kind: "item", id });
  return [
    userMsg(`cards-ask-${agent}`, "이번 주에 할 일 정리해 줘요.", at), botMsg(`cards-reply-${agent}`, "네, 하나씩 올려 둘게요.", at + 60),
    ...CARD_IDS.goals.map((id, i) => itemCard(id, at + 120 + i * 10)), itemCard(CARD_IDS.todo, at + 180),
    botMsg(`report-${REPORT_IDS.long}`, "읽어만 보시면 돼요.", at + 240, { kind: "report", id: REPORT_IDS.long }),
    userMsg(`cards-more-${agent}`, "사진첩은 어떻게 돼요?", at + 300), botMsg(`cards-more-reply-${agent}`, "정할 게 몇 가지 있어요.", at + 360),
    itemCard(CARD_IDS.ended, at + 400), itemCard(CARD_IDS.answered, at + 410),
    ...CARD_IDS.questions.map((id, i) => itemCard(id, at + 420 + i * 10)),
    userMsg(`point-goal-${agent}`, "제목을 견적 양식으로 바꿔 주세요", at + 500, { kind: "item", id: CARD_IDS.goals[0] }),
  ];
}

function wait(ms: number, signal?: AbortSignal, stop?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (stop?.aborted) return resolve();
    if (signal?.aborted) return reject(signal.reason);
    const done = (ok: boolean) => { clearTimeout(timer); signal?.removeEventListener("abort", onCaller); stop?.removeEventListener("abort", onStop); ok ? resolve() : reject(signal?.reason); };
    const onCaller = () => done(false), onStop = () => done(true), timer = setTimeout(onStop, ms);
    signal?.addEventListener("abort", onCaller, { once: true }); stop?.addEventListener("abort", onStop, { once: true });
  });
}

// The files of an agent's work folder that @ can name, and the one picture the fixture message carries.
export const SYNTHETIC_WORK_FILES = ["README.md", "docs/deploy-order.md", "docs/release-notes.md", "scripts/backup.sh", "src/billing/checkout.ts", "src/search/index.ts"] as const;
export const FIXTURE_PICTURE_TEXT = "이 화면 좀 봐 주세요", FIXTURE_REFERENCE = "docs/release-notes.md";
const MAX_PICTURE_CHARS = 20 * 1024 * 1024, MAX_REFERENCES = 50;
const picturesOf = new WeakMap<Scene, Map<string, string[]>>();
const pictureKey = (agent: string, message: string) => `${agent}/${message}`;
const keptParts = (parts: readonly TalkPart[]): MessagePart[] => parts.flatMap((part): MessagePart[] => (part.type === "image" ? [{ type: "image" }] : part.type === "reference" ? [{ type: "reference", kind: part.kind, target: part.target }] : []));
interface Said { readonly message: string; readonly parts: readonly TalkPart[]; }

interface TalkLane { readonly controller: AbortController; readonly done: Promise<void>; settle: () => void; stopped: boolean; closed: boolean; }
function sceneMap<V>(store: WeakMap<Scene, Map<string, V>>, scene: Scene): Map<string, V> {
  let map = store.get(scene);
  if (!map) store.set(scene, (map = new Map()));
  return map;
}
interface TakenId { readonly agent: string; readonly messageId: string; }
const MESSAGE_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const takenIdsOf = new WeakMap<Scene, Map<string, TakenId>>();
const talkLanes = new WeakMap<Scene, Map<string, TalkLane>>(), agentTalksOf = new WeakMap<Scene, Map<string, Msg[]>>(), versions = new WeakMap<Scene, number>(), logs = new WeakMap<Scene, ChangeLog>();
let epochs = 0;

const cancelledFrames = (session: string, run: string, ts: number): AgentTalkEvent[] => [
  { event: "run.cancelled", data: { session_id: session, run_id: run, seq: 1, ts, message_id: `stop-${run}` } },
  { event: "done", data: { session_id: session, run_id: run, seq: 2, ts } },
];

export function syntheticAgentTalkFrames(agent: string, message: string, ts: number, suffix = "", userId = `user-${agent}-${ts}${suffix}`): AgentTalkEvent[] {
  const session = `app-${agent}`, run = `run-${agent}-${ts}${suffix}`, messageId = `msg-${agent}-${ts}${suffix}`;
  let seq = 0;
  const frame = () => ({ session_id: session, run_id: run, seq: (seq += 1), ts });
  return [
    { event: "talk.started", data: { agent, session_id: session, message_id: userId } },
    { event: "run.started", data: { ...frame(), user_message: { role: "user", content: message } } },
    { event: "message.started", data: { ...frame(), message: { id: messageId, role: "assistant" } } },
    ...AGENT_REPLY_DELTAS.map((delta): AgentTalkEvent => ({ event: "assistant.delta", data: { ...frame(), message_id: messageId, delta } })),
    { event: "assistant.completed", data: { ...frame(), message_id: messageId, content: AGENT_REPLY_DELTAS.join("") } },
    { event: "run.completed", data: { ...frame(), message_id: messageId } },
    { event: "done", data: frame() },
  ];
}

const duplicateFrames = (agent: string, messageId: string, ts: number): AgentTalkEvent[] => [
  { event: "talk.started", data: { agent, session_id: `app-${agent}`, message_id: messageId, delivery: "duplicate" } },
  { event: "done", data: { session_id: `app-${agent}`, run_id: `duplicate-${messageId}`, seq: 1, ts } },
];

interface ChangeLog { readonly epoch: number; total: number; readonly events: ChangeEvent[]; }
function logOf(scene: Scene): ChangeLog {
  let log = logs.get(scene);
  if (!log) logs.set(scene, (log = { epoch: (epochs += 1), total: 0, events: [] }));
  return log;
}
const cursorOf = (log: ChangeLog, at: number) => `s.${log.epoch}.${at}`;
function positionOf(log: ChangeLog, cursor: string): number | null {
  const match = /^s\.(\d+)\.(\d+)$/.exec(cursor);
  if (!match || Number(match[1]) !== log.epoch) return null;
  const at = Number(match[2]);
  return at > log.total || at < log.total - log.events.length ? null : at;
}
const eventsAfter = (log: ChangeLog, at: number) => log.events.slice(log.events.length - (log.total - at));

export interface StreamConnection { readonly since: string | null; first: "tail" | "missed" | "resync" | "refused" | "denied"; missed: number; open: boolean; }
interface Connection { readonly handlers: ChangeHandlers; readonly record: StreamConnection; at: number; timer: ReturnType<typeof setInterval> | null; resync: boolean; closed: boolean; }

class SyntheticSubscription implements PushSubscriptionLike {
  constructor(readonly endpoint: string, private readonly dropped: (subscription: SyntheticSubscription) => void) {}
  toJSON(): PushSubscriptionJSON { return { endpoint: this.endpoint, expirationTime: null, keys: { p256dh: `B${"A".repeat(86)}`, auth: "A".repeat(22) } }; }
  async unsubscribe() { this.dropped(this); return true; }
}

export class SyntheticPushManager implements PushManagerLike {
  private current: SyntheticSubscription | null = null;
  private next = 1;
  async getSubscription() { return this.current; }
  async subscribe(options: { userVisibleOnly: true; applicationServerKey: Uint8Array }): Promise<PushSubscriptionLike> {
    if (options.applicationServerKey.length !== 65) throw new DOMException("applicationServerKey is not a P-256 public key", "InvalidAccessError");
    return (this.current ??= this.make());
  }
  rotate(): void { this.current = this.make(); }
  private make() { return new SyntheticSubscription(`https://fcm.googleapis.com/fcm/send/synthetic-${this.next++}`, (s) => { if (this.current === s) this.current = null; }); }
}
export interface SyntheticPush { readonly enabled: boolean; readonly subscriptions: Map<string, PushSubscriptionRequest>; saves: number; removes: number; }

const work = (kind: string, id: string): Omit<ChangeEvent, "at"> => ({ source: "goals", kind, id });
const okData = <T,>(data: T): WriteResult<T> => ({ ok: true, data: structuredClone(data) });
const fail = (status: number, detail: string, code?: string): WriteResult<never> => ({ ok: false, status, detail, code });

function checkTalkBody(body: TalkRequest): ({ ok: true } & Said) | { ok: false; status: number; code: string; message: string } {
  const message = talkText(body).trim(), named = body.parts.some((part) => part.type === "image" || part.type === "reference");
  if (!message && !named) return { ok: false, status: 400, code: "empty_message", message: "message must not be empty" };
  const sent = body.parts.reduce((total, part) => total + (part.type === "image" ? part.url.length : 0), 0);
  if (sent > MAX_PICTURE_CHARS) return { ok: false, status: 413, code: "image_too_large", message: "pictures are larger than 20 MiB" };
  return message.length > 4000 ? { ok: false, status: 413, code: "message_too_long", message: "message is longer than 4000 characters" } : { ok: true, message, parts: body.parts };
}

// One earlier message of the owner with a picture and a reference (`&attached=demo`), so the history's rendering can be driven from the start.
function fixtureMessage(agent: string, at: number, pictures: Map<string, string[]>): Msg {
  const id = `seed-${agent}-attached`, picture = reportImageData(1);
  if (picture) pictures.set(pictureKey(agent, id), [picture]);
  return sentMsg(id, FIXTURE_PICTURE_TEXT, at, [{ type: "image" }, { type: "reference", kind: "file", target: FIXTURE_REFERENCE }]);
}

function noonYesterdaySeconds(): number {
  const at = new Date(nowSeconds() * 1000);
  at.setDate(at.getDate() - 1); at.setHours(12, 0, 0, 0);
  return Math.floor(at.getTime() / 1000);
}

export class SyntheticSource implements Source {
  readonly scene: Scene;
  private readonly served = new Map<string, number>();
  private readonly connections = new Set<Connection>();
  private readonly talkRefusal: TalkRefusal | null;
  private talkLoses: "lost" | "arrived" | null;
  private readonly reportsDemo: boolean;
  private readonly todoCards: boolean;
  private readonly cardsDemo: boolean;
  private readonly chatsDemo: boolean;
  private readonly attachedDemo: boolean;
  private readonly layoutDemo: boolean;
  private readonly longDemo: boolean;
  private readonly script: StreamScript;
  private streamDown: boolean;
  private tokenRefused = false;
  private settingsRead: string | null = null;
  private talkSerial = 0;
  private staleNext: boolean;
  private raceNext: boolean;
  get agentTalks() { return sceneMap(agentTalksOf, this.scene); }
  readonly stream: StreamConnection[] = [];
  reads = 0;
  readonly push: SyntheticPush;
  readonly pushManager = new SyntheticPushManager();
  readonly settingsWrites: { kind: "patch" | "rollback"; ifMatch: string | null; status: number }[] = [];

  constructor(options: { seed?: number; now?: number; manyTodos?: boolean; delegatedTodos?: boolean; manyFinished?: boolean; todoList?: boolean; scene?: Scene; talk?: TalkScript | null; live?: StreamScript; pushOff?: boolean; settings?: SettingsScript | null; reports?: boolean; cards?: boolean; chats?: boolean; attached?: boolean; layout?: boolean; long?: boolean } = {}) {
    this.reportsDemo = options.reports ?? false; this.todoCards = options.todoList ?? false; this.cardsDemo = options.cards ?? false; this.chatsDemo = options.chats ?? false; this.attachedDemo = options.attached ?? false;
    this.layoutDemo = options.layout ?? false;
    this.longDemo = options.long ?? false;
    this.staleNext = options.settings === "stale"; this.raceNext = options.settings === "race"; const script = options.talk ?? null; this.talkLoses = script === "lost" || script === "arrived" ? script : null; this.talkRefusal = this.talkLoses ? null : script as TalkRefusal | null;
    this.push = { enabled: !options.pushOff, subscriptions: new Map(), saves: 0, removes: 0 };
    this.script = options.live ?? "ok"; this.streamDown = this.script === "down";
    const scene = options.scene ?? generateScene(options.seed ?? SYNTHETIC_SEED, {
      now: Math.floor(options.now ?? nowSeconds()), manyTodos: options.manyTodos, delegatedTodos: options.delegatedTodos,
      manyFinished: options.manyFinished, todoList: options.todoList, cards: this.cardsDemo, chats: this.chatsDemo,
      settings: options.settings === "stale" || options.settings === "race" ? null : options.settings,
    });
    const reported = this.reportsDemo ? reportsScene(scene) : scene;
    this.scene = this.cardsDemo ? cardsScene(reported) : reported;
    const lead = this.scene.agents.agents[0]?.id;
    if (this.layoutDemo && lead) this.scene.rows.push(...layoutRows(lead, this.scene.agents.agents[1]?.id, this.scene.now));
  }

  async reportImage(id: string, position: number): Promise<ReportImage> {
    const report = this.scene.reports[id];
    if (report && id === REPORT_IDS.slow && position === 0) await new Promise((r) => setTimeout(r, SLOW_IMAGE_MS));
    const url = report ? reportImageData(position, report.imageRevision ?? 0) : null;
    return url ? { ok: true, url, release: () => {} } : { ok: false, status: 404 };
  }

  async deskFile(repo: string, path: string): Promise<DeskFile> {
    const key = `${repo}/${path}`;
    if (key === "studio/media/session.wav" || VIEW_FILES.has(key)) return { ok: true, kind: "large", size: 734003200, url: null };
    const found = DESK_TEXTS[key];
    if (!found) return { ok: false, status: 404 };
    const blob = new Blob([found[1]], { type: found[0] });
    return { ok: true, kind: "bytes", size: blob.size, blob };
  }

  /** The views of the shared #26 examples, with the data the contract's own GET example shows. */
  readonly viewCore = new SyntheticViews().put(VIEW_EXAMPLES.queue).put(VIEW_EXAMPLES.compare, VIEW_EXAMPLE_DATA);
  async views(): Promise<ViewList> { return { ok: true, views: this.viewCore.list() }; }
  openView = (id: string) => this.viewCore.open(id);
  editView = (edit: ViewEdit) => this.viewCore.edit(edit);
  /** Allowances of the files the two example views name; the views' own agent holds what the core made for it. */
  readonly accessCore = new SyntheticAccess(Object.values(VIEW_EXAMPLES).flatMap((d) => sourceFiles(d).map((s) => s.file)));
  deskAccess = (file: DeskRef) => this.accessCore.access(file);
  allowAccess = (file: DeskRef, shown: string, agent: string, can: AccessCan) => this.accessCore.allow(file, shown, agent, can);
  revokeAccess = (file: DeskRef, agent: string) => this.accessCore.revoke(file, agent);

  async runFile(run: string, name: string): Promise<DeskFile> {
    const known = this.scene.rows.some((item) => item.kind === "task" && item.task.runs.some((r) => r.run === run && r.artifacts.includes(name)));
    return known ? { ok: true, kind: "large", size: 245760, url: null } : { ok: false, status: 404 };
  }

  async picture(path: string): Promise<ReportImage> {
    const drawn = { ok: true as const, url: "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg'/%3E", release: () => {} };
    if (path === `${BOARD_BASE}/person/avatar`) return this.scene.settings.personPicture ? drawn : { ok: false, status: 404 };
    const prefix = `${BOARD_BASE}/agents/`, suffix = "/avatar";
    if (path.startsWith(prefix) && path.endsWith(suffix)) {
      const id = decodeURIComponent(path.slice(prefix.length, -suffix.length));
      if ((this.scene.agents.agents.find((each) => each.id === id) as { avatar?: true } | undefined)?.avatar === true) return drawn;
    }
    return { ok: false, status: 404 };
  }

  private touchReport(id: string, edit: (report: NonNullable<Scene["reports"][string]>) => void): boolean {
    const report = this.scene.reports[id];
    if (!report) return false;
    edit(report); this.changed({ source: "reports", kind: "updated", id });
    return true;
  }
  reportImagesChangedElsewhere = (id: string) => this.touchReport(id, (r) => { r.imageRevision = (r.imageRevision ?? 0) + 1; });
  reportEditedElsewhere = (id: string) => this.touchReport(id, (r) => editedReport(r, Math.floor(nowSeconds())));

  async read<N extends RouteName>(name: N, id?: string): Promise<ReadResult<Routes[N]>> {
    const at = nowSeconds();
    this.reads += 1;
    if (this.tokenRefused) return { kind: "failed", offline: false, at, denied: true };
    const body = bodyOf(this.scene, name, id);
    if (body === undefined) return { kind: "missing", at };
    const key = `${name}:${id ?? ""}`, version = versions.get(this.scene) ?? 0;
    if (name === "settings") this.settingsRead = revisionOf(this.scene.settings).id;
    if (this.served.get(key) === version) return { kind: "unchanged", at };
    this.served.set(key, version);
    return { kind: "data", data: structuredClone(body) as Routes[N], at };
  }

  async answer(id: string, body: Answer): Promise<WriteResult<Items>> {
    const row = this.scene.rows.find((each) => each.id === id);
    if (!row || row.kind !== "todo") return fail(404, `no wait ${id}`);
    // A question that went ahead on its recommendation can still be answered: another option corrects it (lina#709).
    if (!row.on_person && !row.todo.went_ahead) return fail(409, `${id} is not waiting on the person`);
    if (["option", "text", "rest"].filter((k) => k in body).length !== 1) return fail(400, "answer takes exactly one of option, text and rest");
    const at = Math.floor(nowSeconds()), closing: [TodoItem, string][] = [];
    if ("option" in body) {
      if (!row.todo.options.includes(body.option)) return fail(400, `${body.option} is not one of the options`);
      closing.push([row, body.option]);
    } else if ("text" in body) {
      const text = body.text.trim();
      if (!text && row.todo.options.length) return fail(400, "text must not be empty");
      closing.push([row, text]);
    } else {
      const open = this.scene.rows.filter((e): e is TodoItem => e.kind === "todo" && e.goal_id !== null && e.goal_id === row.goal_id
        && !closedItem(e) && (e.on_person || e.todo.went_ahead) && !e.todo.approval && !e.todo.judgement && !!e.todo.recommend);
      if (!open.includes(row)) return fail(400, `${id} recommends nothing`);
      closing.push(...open.map((e): [TodoItem, string] => [e, e.todo.recommend ?? ""]));
    }
    for (const [wait, answer] of closing) Object.assign(wait, { state: "done", on_person: false, since: at }) && Object.assign(wait.todo, { answer, answered_by: "person", went_ahead: false });
    this.changed(...closing.map(([wait]) => work("answered", wait.id)));
    return okData(itemsBody(this.scene.rows));
  }

  async addItem(body: NewItem): Promise<WriteResult<Item>> {
    const text = body.text.trim();
    if (!text) return fail(400, "text is required");
    if (text.length > 2000) return fail(400, "text must be 1-2000 characters after trimming");
    if (body.due != null && !/^\d{4}-\d{2}-\d{2}$/.test(body.due)) return fail(400, `due must be YYYY-MM-DD, not ${body.due}`);
    const keeper = body.agent ?? this.scene.settings.linaAgent;
    if (!keeper) return fail(400, "no_agent");
    if (!this.scene.agents.agents.some((a) => a.id === keeper)) return fail(body.agent === undefined ? 400 : 404, body.agent === undefined ? "no_agent" : `no agent ${keeper}`);
    const id = `T${Math.max(0, ...this.scene.rows.flatMap((r) => (/^T\d+$/.test(r.id) ? [Number(r.id.slice(1))] : []))) + 1}`;
    const row: TodoItem = {
      id, kind: "todo", title: text, state: "waiting", detail: [], since: Math.floor(nowSeconds()), line: "", agent: keeper, doer: null, on_person: true, goal_id: null, task_id: null, conversation_id: null, due: body.due ?? null,
      todo: { options: [], reason: "", material: "", answer: null, note: null, answered_by: null, answer_source: null, opened_by: "person", judgement: false, went_ahead: false, endable: true, assignedAgent: null, prepared: null },
    };
    this.scene.rows.push(row); this.changed(work("created", id));
    return okData(row);
  }

  async talk(id: string, body: TalkRequest, signal?: AbortSignal): Promise<AgentTalkResult> {
    const row = this.scene.rows.find((e) => e.id === id);
    return row ? this.startTalk(row.doer ?? row.agent, body, signal, this.talkRefusal, `-${id}`) : { ok: false, status: 404, code: "unknown_item", message: `no item ${id}` };
  }

  async agentTalk(agent: string, body: TalkRequest, signal?: AbortSignal): Promise<AgentTalkResult> {
    if (!this.scene.agents.agents.some((e) => e.id === agent)) return { ok: false, status: 404, code: "unknown_agent", message: `no agent ${agent}` };
    const refusal = this.talkRefusal === "busy" || this.talkRefusal === "down" ? this.talkRefusal : null;
    return this.startTalk(agent, body, signal, refusal, "", async (message) => {
      if (!this.cardsDemo || body.parts.some((part) => part.type !== "text")) return;
      const carded = new Set(this.agentHistory(agent).flatMap((m) => (m.ref?.kind === "item" ? [m.ref.id] : [])));
      // An approval card ends only on its own approve or reject, never on a chat message (lina#772).
      const q = this.scene.rows.filter((r): r is TodoItem => r.kind === "todo" && r.state === "waiting" && r.todo.options.length > 0 && !r.todo.approval && carded.has(r.id)).sort((a, b) => b.since - a.since)[0];
      if (q) await this.answer(q.id, { text: message });
    }, true);
  }

  private async startTalk(agent: string, body: TalkRequest, signal: AbortSignal | undefined, refusal: TalkRefusal | null, suffix: string, before?: (msg: string) => Promise<void>, persist = false): Promise<AgentTalkResult> {
    const checked = checkTalkBody(body);
    if (!checked.ok) return checked;
    const taken = this.takenIds, repeat = body.id === undefined ? undefined : taken.get(body.id);
    if (body.id !== undefined && !MESSAGE_ID.test(body.id)) return { ok: false, status: 400, code: "invalid_talk_body", message: "id must be a UUID" };
    if (repeat) return repeat.agent === agent ? { ok: true, events: this.repeated(agent, repeat.messageId) } : { ok: false, status: 409, code: "id_in_use", message: "id names a message of another agent" };
    if (refusal) return { ok: false, ...TALK_REFUSED[refusal] };
    await before?.(checked.message);
    const ahead = sceneMap(talkLanes, this.scene).get(agent);
    if (ahead) return { ok: true, events: this.followAgent(agent, checked, ahead, body.after_this, signal, body.id) };
    const at = nowSeconds(), userId = body.id === undefined ? `user-${agent}-${at}${suffix}` : sentMessageId(agent, body.id), frames = syntheticAgentTalkFrames(agent, checked.message, at, suffix, userId);
    const losing = persist ? this.talkLoses : null;
    if (losing) this.talkLoses = null;
    if (losing === "lost") return { ok: false, status: 0, code: null };
    if (body.id !== undefined) taken.set(body.id, { agent, messageId: userId });
    const onFrame = persist ? (frame: AgentTalkEvent) => this.keepReply(agent, userId, checked, at, frame) : undefined;
    if (losing === "arrived") {
      // The core took the message and answered it in full; only the answer never reached the page, so no change is told either.
      for (const frame of frames) onFrame?.(frame);
      return { ok: false, status: 0, code: null };
    }
    return { ok: true, events: this.runTurn(agent, frames, signal, onFrame) };
  }

  private get takenIds() { return sceneMap(takenIdsOf, this.scene); }

  private async *repeated(agent: string, messageId: string): AsyncGenerator<AgentTalkEvent> {
    this.talked(agent);
    yield* duplicateFrames(agent, messageId, nowSeconds());
  }

  async itemTalkHistory(id: string): Promise<ReadResult<AgentTalkHistory>> {
    const row = this.scene.rows.find((e) => e.id === id);
    const messages: Msg[] = row?.id === "G1" ? [
      { id: "goal-G1-ask", role: "user", content: "이번 릴리스 노트는 어디까지 정리됐어요?", timestamp: row.since },
      { id: "goal-G1-reply", role: "assistant", content: "변경 목록은 모았고, 항목별 설명을 쓰고 있어요.", timestamp: row.since + 60 },
      { id: "goal-G1-more", role: "user", content: "깨지는 변경은 맨 위에 올려 주세요.", timestamp: row.since + 120 },
    ] : [];
    return { kind: "data", data: { agent: row?.agent ?? "", session_id: messages.length ? `goal-${id}` : null, messages }, at: nowSeconds() };
  }

  async reopen(id: string): Promise<WriteResult<Item>> {
    const row = this.scene.rows.find((e) => e.id === id);
    if (!row || row.kind !== "todo") return fail(404, "no to-do has this id");
    if (row.state !== "done" || row.todo.answered_by !== "person") return fail(409, "the to-do is open, or an answer or the core ended it");
    Object.assign(row, { state: "waiting", on_person: true, since: Math.floor(nowSeconds()) });
    Object.assign(row.todo, { answer: null, answered_by: null });
    this.changed(work("todo", row.id));
    return okData(row);
  }

  async rename(id: string, body: NewTitle): Promise<WriteResult<Item>> {
    const row = this.scene.rows.find((e) => e.id === id);
    if (!row || row.kind !== "goal") return fail(404, "no goal has this id", "unknown_item");
    const title = body.title.trim();
    if (!title) return fail(400, "the title is empty", "empty_title");
    if (title !== row.title) { row.title = title; this.changed(work("goal", row.id)); }
    return okData(row);
  }

  async markNoticeRead(id: string): Promise<WriteResult<Notice>> {
    const notice = this.scene.notices.find((e) => e.id === id);
    if (!notice) return fail(404, "unknown_notice");
    if (!notice.read) { notice.read = true; this.changed(work("notice", id)); }
    return okData(notice);
  }

  async markNoticesRead(through: string): Promise<WriteResult<NoticeUnread>> {
    const cursor = this.scene.notices.find((e) => e.id === through);
    if (!cursor) return fail(404, "unknown_notice");
    let marked = false;
    for (const n of this.scene.notices) if (!n.read && n.at <= cursor.at) { n.read = true; marked = true; }
    if (marked) this.changed(work("notice", through));
    return { ok: true, data: { unread: this.scene.notices.filter((n) => !n.read).length } };
  }

  noticeSentence(id: string, sentence: string): void {
    const notice = this.scene.notices.find((e) => e.id === id);
    if (notice && notice.sentence !== sentence) { notice.sentence = sentence; this.changed(work("notice", id)); }
  }
  noticeArrives(notice: Omit<Notice, "read">): void { this.scene.notices.unshift({ ...notice, read: false }); this.changed(work("notice", notice.id)); }

  stopAgentTalk(agent: string): Promise<WriteResult<null>> {
    const lane = sceneMap(talkLanes, this.scene).get(agent);
    if (lane) { lane.stopped = true; lane.controller.abort(); }
    return Promise.resolve({ ok: true, data: null });
  }

  private keepReply(agent: string, userId: string, said: Said, at: number, frame: AgentTalkEvent): void {
    if (frame.event !== "assistant.completed") return;
    const pictures = said.parts.flatMap((part) => (part.type === "image" ? [part.url] : []));
    if (pictures.length) sceneMap(picturesOf, this.scene).set(pictureKey(agent, userId), pictures);
    this.agentHistory(agent).push(sentMsg(userId, said.message, at, keptParts(said.parts)), botMsg(frame.data.message_id, frame.data.content, nowSeconds()));
  }

  async talkImage(agent: string, message: string, position: number): Promise<ReportImage> {
    const url = sceneMap(picturesOf, this.scene).get(pictureKey(agent, message))?.[position];
    return url ? { ok: true, url, release: () => {} } : { ok: false, status: 404 };
  }

  async talkReferences(agent: string, q: string): Promise<ReadResult<TalkReferences>> {
    const at = nowSeconds();
    if (!this.scene.agents.agents.some((e) => e.id === agent)) return { kind: "missing", at };
    const needle = q.toLowerCase();
    return { kind: "data", data: { files: SYNTHETIC_WORK_FILES.filter((path) => path.toLowerCase().includes(needle)).slice(0, MAX_REFERENCES).map((path) => ({ path })) }, at };
  }

  private async *runTurn(agent: string, frames: readonly AgentTalkEvent[], signal: AbortSignal | undefined, onFrame?: (frame: AgentTalkEvent) => void, waitFor?: { ahead: TalkLane; started: AgentTalkEvent }): AsyncGenerator<AgentTalkEvent> {
    if (waitFor) {
      yield waitFor.started; await waitFor.ahead.done;
      if (signal?.aborted) return;
      if (waitFor.ahead.stopped) {
        const session = "session_id" in waitFor.started.data && typeof waitFor.started.data.session_id === "string" ? waitFor.started.data.session_id : `app-${agent}`;
        yield* cancelledFrames(session, `run-${agent}-stop`, 0); return;
      }
    }
    let settle!: () => void;
    const lane: TalkLane = { controller: new AbortController(), done: new Promise<void>((r) => { settle = r; }), settle, stopped: false, closed: false };
    sceneMap(talkLanes, this.scene).set(agent, lane);
    const seed = frames.find((f) => f.event === "run.started") ?? frames[0], data = seed?.data as { session_id?: string; run_id?: string; ts?: number } | undefined;
    const stopFrames = () => cancelledFrames(data?.session_id ?? `app-${agent}`, data?.run_id ?? `run-${agent}-stop`, typeof data?.ts === "number" ? data.ts : 0);
    try {
      for (const frame of frames) {
        await wait(TALK_FRAME_MS, signal, lane.controller.signal);
        if (lane.stopped) { yield* stopFrames(); return; }
        onFrame?.(frame); yield frame;
      }
    } catch (error) { if (lane.stopped) { yield* stopFrames(); return; } throw error; }
    finally {
      if (!lane.closed) {
        lane.closed = true;
        const lanes = sceneMap(talkLanes, this.scene);
        if (lanes.get(agent) === lane) lanes.delete(agent);
        lane.settle();
      }
      this.talked(agent);
    }
  }

  private followAgent(agent: string, said: Said, ahead: TalkLane, afterThis: boolean, signal?: AbortSignal, id?: string): AsyncGenerator<AgentTalkEvent> {
    const at = nowSeconds(), suffix = `-${(this.talkSerial += 1)}`, userId = id === undefined ? `user-${agent}-${at}${suffix}` : sentMessageId(agent, id);
    const frames = syntheticAgentTalkFrames(agent, said.message, at, suffix, userId), started = frames[0];
    if (id !== undefined) this.takenIds.set(id, { agent, messageId: userId });
    if (!afterThis) return (async function* () {
      if (started.event === "talk.started") yield { ...started, data: { ...started.data, message_id: userId, delivery: "steered" } };
      yield { event: "done", data: { session_id: `app-${agent}`, run_id: `steer-${userId}`, seq: 1, ts: at } };
    })();
    const queued = started.event === "talk.started" ? { ...started, data: { ...started.data, message_id: userId, delivery: "queued" as const } } : started;
    return this.runTurn(agent, frames.slice(1), signal, (frame) => this.keepReply(agent, userId, said, at, frame), { ahead, started: queued });
  }

  protected talked(agent: string): void {
    const card = this.scene.agents.agents.find((e) => e.id === agent);
    if (card) card.last_message_at = nowSeconds();
    this.changed({ source: "talk", kind: "message", id: agent });
  }

  async agentTalkHistory(agent: string): Promise<ReadResult<AgentTalkHistory>> {
    const at = nowSeconds();
    if (!this.scene.agents.agents.some((e) => e.id === agent)) return { kind: "missing", at };
    const messages = this.agentHistory(agent);
    return { kind: "data", data: { agent, session_id: messages.length ? `app-${agent}` : null, messages: structuredClone(messages) }, at };
  }

  private agentHistory(agent: string): Msg[] {
    let kept = this.agentTalks.get(agent);
    if (!kept) {
      const noon = noonYesterdaySeconds(), [first, , third] = this.scene.agents.agents;
      if (this.layoutDemo && agent === first?.id) {
        kept = (this.longDemo ? longMessages : layoutMessages)(agent, this.scene.now, userMsg, botMsg);
      } else if (agent === first?.id) {
        kept = [...(this.attachedDemo ? [fixtureMessage(agent, noon - 120, sceneMap(picturesOf, this.scene))] : []), userMsg(`seed-${agent}-user`, "어디까지 왔어요?", noon), botMsg(`seed-${agent}-assistant`, "변경 목록을 모으는 중이에요. 배포 순서는 답을 기다려요.", noon + 60), ...(this.reportsDemo ? reportMessages(noon + 120) : []), ...(this.cardsDemo ? cardMessages(agent, noon + 180) : [])];
      } else if (this.chatsDemo && agent === third?.id) {
        kept = [userMsg(`seed-${agent}-user`, "분기 숫자는 언제 나와요?", noon - 86_400), botMsg(`seed-${agent}-assistant`, "금요일까지 정리해서 올릴게요.", noon - 86_400 + 60)];
      } else kept = [];
      if (this.todoCards) {
        const cards = this.scene.rows.filter((r) => r.agent === agent && !closedItem(r) && (r.kind === "goal" || (r.kind === "todo" && r.on_person))).map((r) => botMsg(`card-${r.id}`, "", r.since, { kind: "item", id: r.id }));
        kept = [...cards, ...kept].sort((a, b) => (a.timestamp ?? 0) - (b.timestamp ?? 0));
      }
      this.agentTalks.set(agent, kept);
    }
    return kept;
  }

  changes(since: string | null, handlers: ChangeHandlers): ChangeSocket {
    const record: StreamConnection = { since, first: "refused", missed: 0, open: false }, connection: Connection = { handlers, record, at: 0, timer: null, resync: false, closed: false };
    this.stream.push(record);
    const opening = this.stream.length === 1;
    queueMicrotask(() => {
      if (connection.closed) return;
      if (this.streamDown) { connection.closed = true; handlers.closed(false); return; }
      if (this.tokenRefused) { connection.closed = true; record.first = "denied"; handlers.closed(true); return; }
      const log = logOf(this.scene), at = since === null ? log.total : positionOf(log, since);
      let message: ChangeMessage;
      if (at === null) { record.first = "resync"; message = { cursor: cursorOf(log, log.total), resync: true }; }
      else { const missed = eventsAfter(log, at); record.first = since === null ? "tail" : "missed"; record.missed = missed.length; message = { cursor: cursorOf(log, log.total), events: missed }; }
      record.open = true; connection.at = log.total; this.connections.add(connection);
      connection.timer = setInterval(() => this.tick(connection), STREAM_TICK_MS);
      handlers.message(message);
      if (opening) {
        const timers: Partial<Record<StreamScript, [number, () => void]>> = {
          drop: [STREAM_DROP_AFTER_MS, () => { this.dropStreams(); void this.addItem({ agent: this.scene.agents.agents[0].id, text: OTHER_DEVICE_ITEM, due: null }); }],
          resync: [STREAM_RESYNC_AFTER_MS, () => this.resyncStreams()], token: [STREAM_RESTART_AFTER_MS, () => this.restartCore()],
          talk: [STREAM_TALK_AFTER_MS, () => {
            const a = this.scene.agents.agents[0]?.id, t = nowSeconds();
            if (a) { this.agentHistory(a).push(userMsg(`user-${a}-${t}`, OTHER_DEVICE_MESSAGE, t), botMsg(`msg-${a}-${t}`, AGENT_REPLY_DELTAS.join(""), t)); this.talked(a); }
          }],
        };
        const scheduled = timers[this.script];
        if (scheduled) setTimeout(scheduled[1], scheduled[0]);
      }
    });
    return { close: () => this.end(connection, false) };
  }

  dropStreams(): void { for (const c of [...this.connections]) this.end(c, true); }
  resyncStreams(): void { for (const c of this.connections) c.resync = true; }
  restartCore(): void { this.dropStreams(); this.tokenRefused = true; }
  setStreamDown(down: boolean): void { this.streamDown = down; }
  async pushKey(): Promise<ReadResult<PushKey>> { const enabled = this.push.enabled; return { kind: "data", data: { version: 1, enabled, publicKey: enabled ? SYNTHETIC_PUSH_KEY : null }, at: nowSeconds() }; }

  async savePushSubscription(body: PushSubscriptionRequest): Promise<WriteResult<PushSubscriptionResult>> {
    if (!this.push.enabled) return fail(503, "push is not set up");
    let host = "";
    try { const url = new URL(body.endpoint); host = url.protocol === "https:" ? url.hostname : ""; } catch { host = ""; }
    if (!PUSH_HOSTS.some((r) => r.test(host))) return fail(400, "endpoint is not a known push service");
    if (base64UrlBytes(body.keys.p256dh).length !== 65 || base64UrlBytes(body.keys.auth).length !== 16) return fail(400, "keys are not a P-256 key and a 16-byte secret");
    const created = !this.push.subscriptions.has(body.endpoint);
    this.push.subscriptions.set(body.endpoint, structuredClone(body)); this.push.saves += 1;
    return okData({ ok: true, id: ([...this.push.subscriptions.keys()].indexOf(body.endpoint) + 1).toString(16).padStart(32, "0"), created });
  }
  removePushSubscription = async (body: PushRemoveRequest): Promise<WriteResult<PushRemoveResult>> => ({ ok: true, data: { ok: true, removed: (this.push.removes += 1, this.push.subscriptions.delete(body.endpoint)) } });

  async signInDevice(name: string, tool: string): Promise<WriteResult<DeviceAsk>> {
    const machine = this.scene.devices.nodes.find((e) => e.name === name), found = machine?.tools.find((e) => e.name === tool);
    if (!machine) return fail(404, "no work machine has this name");
    if (!found) return fail(404, "the machine reports no tool of this name");
    found.signingIn = true; this.changed(work("machine", name));
    return okData({ ok: true, device: name, action: "sign-in", state: "started" });
  }

  async inviteNode(name: string): Promise<WriteResult<NodeInvite>> {
    const nodes = this.scene.devices.nodes, keeper = this.scene.agents.agents[0]?.id;
    if (name.trim().length < 1 || name.length > 64) return fail(400, "name must be 1 to 64 characters", "invalid_name");
    if (nodes.some((e) => e.name === name && e.joined)) return fail(409, "a node of this name has joined", "node_exists");
    if (!keeper) return fail(409, "no agent can keep this node", "no_keeper");
    if (!nodes.some((e) => e.name === name)) nodes.push({ ...machineRow(name, keeper, null, 1, 0, []), os: null, arch: null, cpus: null, memory: null });
    this.changed(work("machine", name));
    setTimeout(() => this.nodeJoins(name), NODE_JOIN_MS);
    return okData({ name, code: NODE_INVITE_CODE, expires_in: NODE_INVITE_S });
  }
  nodeJoins(name: string): void {
    const node = this.scene.devices.nodes.find((e) => e.name === name);
    if (!node || node.joined) return;
    Object.assign(node, machineRow(name, node.keeper, this.scene.devices.at, 1, 0, ["글결"]));
    this.changed(work("machine", name));
  }

  async patchSettings(patch: SettingsPatch, revision: string): Promise<WriteResult<SettingsWritten>> {
    if (this.settingsRead !== null && this.settingsRead !== revision) return NOT_THE_READ;
    return this.writeSettings("patch", () => mergePatch(currentSettings(this.scene.settings), patch), { kind: "app", principal: SETTINGS_WRITER.principal, device: SETTINGS_WRITER.device });
  }
  async rollbackSettings(revision: string): Promise<WriteResult<SettingsWritten>> {
    if (this.settingsRead !== null && this.settingsRead !== revision) return NOT_THE_READ;
    const { revisions } = this.scene.settings;
    if (revisions.length < 2) { this.settingsWrites.push({ kind: "rollback", ifMatch: null, status: 422 }); return fail(422, "there is no revision to roll back to"); }
    return this.writeSettings("rollback", () => revisions[revisions.length - 2], { kind: "rollback", principal: SETTINGS_WRITER.principal, device: SETTINGS_WRITER.device }, revisionOf(this.scene.settings).id);
  }
  settingsWrittenElsewhere(device = "솔방울"): void {
    const cap = currentSettings(this.scene.settings).devices?.nodes?.[device]?.cap ?? 1;
    this.settingsPatchedElsewhere({ devices: { nodes: { [device]: { cap: cap + 1 } } } });
  }
  settingsPatchedElsewhere(patch: SettingsPatch): { ok: true; rev: string } | { ok: false; detail: string } {
    const settings = mergePatch(currentSettings(this.scene.settings), patch), errors = validate(settings);
    if (errors.length) return { ok: false, detail: invalidDetail(errors) };
    const line = writeRevision(this.scene.settings, settings, { kind: "app", principal: SETTINGS_WRITER.principal, device: SETTINGS_WRITER.other }, Math.floor(nowSeconds()));
    if (line) this.changed({ source: "settings", kind: "revised", id: line.rev });
    return { ok: true, rev: revisionOf(this.scene.settings).id };
  }
  modelChangedElsewhere(id: string, changes: Partial<Pick<SettingsModel, "state" | "left" | "resetAt">>): void {
    const model = this.scene.settings.models.find((e) => e.id === id);
    if (!model) return;
    Object.assign(model, changes); this.changed({ source: "settings", kind: "revised", id: revisionOf(this.scene.settings).id });
  }

  private writeSettings(kind: "patch" | "rollback", next: () => Settings, by: SettingsAuditLine["by"], rollbackOf?: string): WriteResult<SettingsWritten> {
    const ifMatch = this.settingsRead, refuse = (status: number, detail: string) => { this.settingsWrites.push({ kind, ifMatch, status }); return fail(status, detail); };
    if (!this.scene.settings.writable) return refuse(403, "only the owner on an owner device writes the settings");
    if (this.staleNext) { this.staleNext = false; this.settingsWrittenElsewhere(); }
    const now = revisionOf(this.scene.settings).id;
    if (ifMatch === null) return refuse(428, "If-Match is required: read the settings first");
    if (ifMatch !== now) return refuse(412, `the settings changed since you read them (now ${now}): read again`);
    const settings = next(), errors = validate(settings);
    if (errors.length) return refuse(422, invalidDetail(errors));
    const line = writeRevision(this.scene.settings, settings, by, Math.floor(nowSeconds()), rollbackOf);
    this.settingsWrites.push({ kind, ifMatch, status: 200 });
    if (line) this.changed({ source: "settings", kind: rollbackOf ? "rolled_back" : "revised", id: line.rev });
    const written: WriteResult<SettingsWritten> = { ok: true, data: { ok: true, changes: line?.changes ?? [], revision: revisionOf(this.scene.settings) } };
    if (this.raceNext) { this.raceNext = false; this.settingsWrittenElsewhere(); }
    return written;
  }

  private end(connection: Connection, notify: boolean): void {
    if (connection.timer !== null) clearInterval(connection.timer);
    Object.assign(connection, { timer: null, closed: true }); connection.record.open = false;
    if (this.connections.delete(connection) && notify) connection.handlers.closed(false);
  }
  private tick(connection: Connection): void {
    const log = logOf(this.scene);
    if (connection.resync) { connection.resync = false; connection.at = log.total; connection.handlers.message({ cursor: cursorOf(log, log.total), resync: true }); return; }
    if (connection.at === log.total) return;
    const events = eventsAfter(log, connection.at);
    connection.at = log.total; connection.handlers.message({ cursor: cursorOf(log, log.total), events });
  }
  protected changed(...events: Omit<ChangeEvent, "at">[]): void {
    versions.set(this.scene, (versions.get(this.scene) ?? 0) + 1);
    const log = logOf(this.scene), at = Math.floor(nowSeconds());
    log.events.push(...events.map((e) => ({ ...e, at }))); log.total += events.length;
    if (log.events.length > STREAM_HISTORY) log.events.splice(0, log.events.length - STREAM_HISTORY);
  }
}
