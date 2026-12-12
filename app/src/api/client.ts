import type { components as Talk, paths as TalkPaths } from "./talk.generated";
import type { components as Goals, paths as GoalsPaths } from "./goals.generated";
import type { components as World, paths as WorldPaths } from "./world.generated";
import type { components as Platform, paths as PlatformPaths } from "./platform.generated";

export type WorkState = "planned" | "in_progress" | "waiting" | "done" | "stopped";
export type SourceError = Platform["schemas"]["SourceError"];
export type ChangeEvent = Platform["schemas"]["ChangeEvent"]; export type ChangeBatch = Platform["schemas"]["ChangeBatch"];
export type ChangeResync = Platform["schemas"]["ChangeResync"]; export type ChangeMessage = Platform["schemas"]["ChangeMessage"];
type JsonBody<T> = T extends { requestBody?: { content: { "application/json": infer Body } } } ? Body : never;
type Json<T> = T extends { responses: { 200: { content: { "application/json": infer Body } } } } ? Body : never;
export type Item = Goals["schemas"]["Item"]; export type Items = Goals["schemas"]["Items"];
export type GoalItem = Goals["schemas"]["GoalItem"]; export type TaskItem = Goals["schemas"]["TaskItem"];
export type TodoItem = Goals["schemas"]["TodoItem"]; export type Run = Goals["schemas"]["Run"];
export type NewItem = Goals["schemas"]["NewItem"]; export type Notice = Talk["schemas"]["Notice"];
export type NoticeUnread = Talk["schemas"]["NoticeUnread"]; export type NewTitle = Goals["schemas"]["NewTitle"];
// Views (lina#26): the schemas are #26's, in docs/api/goals.yaml.
export type ViewDefinitionDoc = Goals["schemas"]["ViewDefinition"]; export type DeskViewRead = Goals["schemas"]["DeskView"];
export type ViewShownSource = Goals["schemas"]["ViewShown"]; export type DeskViewEditBody = Goals["schemas"]["DeskViewEdit"];
export type DeskViewSavedBody = Goals["schemas"]["DeskViewSaved"]; export type DeskViewConflictBody = Goals["schemas"]["DeskViewConflict"];
export type ViewChangeBody = Goals["schemas"]["ViewChange"]; export type ViewRecordBody = Goals["schemas"]["ViewRecord"];
export type DeskViewsList = Goals["schemas"]["DeskViews"];
export type Answer = Goals["schemas"]["Answer"]; export type CoreReportSummary = Goals["schemas"]["CoreReportSummary"];
export type CoreReport = Goals["schemas"]["CoreReport"]; export type CoreReportList = Goals["schemas"]["CoreReportList"];
export type AgentCard = World["schemas"]["AgentCard"]; export type AgentList = World["schemas"]["AgentList"];
export type Settings = Platform["schemas"]["Settings"]; export type SettingsView = Platform["schemas"]["SettingsView"];
export type SettingsDevice = Platform["schemas"]["Device"]; export type SettingsRunner = Platform["schemas"]["Runner"];
export type SettingsRule = Platform["schemas"]["Rule"]; export type SettingsRevision = Platform["schemas"]["Revision"];
export type SettingsHistory = Platform["schemas"]["HistoryView"]; export type SettingsAuditLine = Platform["schemas"]["AuditLine"];
export type SettingsChange = Platform["schemas"]["Change"]; export type SettingsModels = Platform["schemas"]["ModelsView"];
export type SettingsModel = Platform["schemas"]["Model"]; export type SettingsModelCheck = Platform["schemas"]["ModelCheck"];
export type SettingsWritten = Platform["schemas"]["WriteResult"]; export type SettingsChangeEvent = Platform["schemas"]["SettingsChangeEvent"];
export type SettingsPatch = { readonly [key: string]: unknown };
export type DeskTree = Goals["schemas"]["DeskTree"]; export type DeskRepo = Goals["schemas"]["DeskRepo"];
export type NodesView = Platform["schemas"]["NodesView"];
export type MachineTool = Platform["schemas"]["RecordNode"]["tools"][number];
export type DeviceAsk = Platform["schemas"]["DeviceAsk"];
export type RecordNode = Platform["schemas"]["RecordNode"]; export type NodeInvite = Platform["schemas"]["NodeInvite"];

export type Routes = {
  items: Json<GoalsPaths["/goals/items"]["get"]>; item: Json<GoalsPaths["/goals/items/{id}"]["get"]>;
  agents: Json<WorldPaths["/agents"]["get"]>; settings: Json<PlatformPaths["/settings"]["get"]>;
  settingsHistory: Json<PlatformPaths["/settings/history"]["get"]>; settingsModels: Json<PlatformPaths["/settings/models"]["get"]>;
  devices: Json<PlatformPaths["/nodes"]["get"]>; status: Json<PlatformPaths["/status/checks"]["get"]>;
  reports: Json<GoalsPaths["/reports"]["get"]>; report: Json<GoalsPaths["/reports/{id}"]["get"]>;
  desk: Json<GoalsPaths["/desk/tree"]["get"]>; notices: Json<TalkPaths["/notices"]["get"]>;
};
export type RouteName = keyof Routes;

export const BOARD_BASE = "/api/lina", NOTICE_PAGE = 100, FINAL_LIMIT = 50, ITEMS_PATH = `${BOARD_BASE}/goals/items`;
export const SETTINGS_PATH = `${BOARD_BASE}/settings`, SETTINGS_ROLLBACK_PATH = `${SETTINGS_PATH}/rollback`;
export const SETTINGS_HISTORY = { recent: "5", all: "500" } as const;
export const EVENTS_PATH = `${BOARD_BASE}/events`, EVENTS_TICKET_PATH = `${BOARD_BASE}/events/ticket`;
export const NOTICES_READ_PATH = `${BOARD_BASE}/notices/read`;
export const PUSH_KEY_PATH = `${BOARD_BASE}/push/key`, PUSH_SUBSCRIPTIONS_PATH = `${BOARD_BASE}/push/subscriptions`, PUSH_REMOVE_PATH = `${PUSH_SUBSCRIPTIONS_PATH}/remove`;
const itemAction = (id: string, action: string) => `${ITEMS_PATH}/${encodeURIComponent(id)}/${action}`;
export const finalItems = (limit: number = FINAL_LIMIT) => `final:${limit}`, conversationItems = (id: string) => `conversation:${id}`;
export const noticeReadPath = (id: string) => `${BOARD_BASE}/notices/${encodeURIComponent(id)}/read`, noticesBefore = (id: string) => `before:${id}`;
export const answerPath = (id: string) => itemAction(id, "answer"), reopenPath = (id: string) => itemAction(id, "reopen"), titlePath = (id: string) => itemAction(id, "title");
export type EventsTicket = { ticket: string; expires_in: number };
export type TalkRequest = JsonBody<TalkPaths["/goals/items/{item_id}/talk"]["post"]>;
export type ClientName = Talk["parameters"]["Client"];
export const CLIENT_HEADER = "X-Lina-Client";
/** The id the history gives a message sent with a client-made id (docs/api/talk.yaml, SentMessageId). */
export const sentMessageId = (agent: string, id: string): string => `agent:${agent}:${id.replaceAll("-", "").toLowerCase()}`;
/** A version 4 UUID for a message. `crypto.randomUUID` exists only in a secure context, and the app is also opened over plain http on a private network, where `getRandomValues` still works. */
export function newMessageId(): string {
  if (typeof crypto.randomUUID === "function") return crypto.randomUUID();
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}
export const talkText = (body: TalkRequest): string => body.parts.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("\n\n");
export type AgentTalkEvent = Talk["schemas"]["AgentTalkEvent"]; export type ToolStep = Talk["schemas"]["ToolStep"]; export type UsedTool = Talk["schemas"]["UsedTool"];
export type AgentTalkHistory = Talk["schemas"]["AgentTalkHistory"]; export type TalkPart = Talk["schemas"]["TalkPart"];
export type MessagePart = Talk["schemas"]["MessagePart"]; export type TalkReferences = Talk["schemas"]["TalkReferences"]; export type PushKey = Platform["schemas"]["PushKey"];
export type PushSubscriptionRequest = Platform["schemas"]["SubscriptionRequest"]; export type PushSubscriptionResult = Platform["schemas"]["SubscriptionResult"];
export type PushRemoveRequest = Platform["schemas"]["RemoveRequest"]; export type PushRemoveResult = Platform["schemas"]["RemoveResult"];
export type PushMessage = Platform["schemas"]["PushMessage"]; export type PushShowMessage = Platform["schemas"]["ShowMessage"];
export const talkPath = (itemId: string) => `${BOARD_BASE}/goals/items/${encodeURIComponent(itemId)}/talk`;
export const agentTalkPath = (agent: string) => `${BOARD_BASE}/agents/${encodeURIComponent(agent)}/talk`;
export const talkImagePath = (agent: string, message: string, position: number) => `${agentTalkPath(agent)}/messages/${encodeURIComponent(message)}/images/${position}`;
export const talkReferencesPath = (agent: string, q: string) => `${agentTalkPath(agent)}/references?q=${encodeURIComponent(q)}`;
export const agentTalkStopPath = (agent: string) => `${agentTalkPath(agent)}/stop`;
export const reportKey = (id: string, version?: number) => (version === undefined ? id : `${id}@${version}`);
export const reportImagePath = (id: string, position: number) => `/reports/${encodeURIComponent(id)}/images/${position}`;

export function routePath(name: RouteName, id?: string): string {
  const enc = id === undefined ? "" : encodeURIComponent(id);
  if (name === "items") {
    if (id === undefined) return ITEMS_PATH;
    const [filter, value] = id.split(":");
    return filter === "conversation" ? `${ITEMS_PATH}?conversation=${encodeURIComponent(value)}`
      : filter === "final" ? `${ITEMS_PATH}?final=true&limit=${encodeURIComponent(value ?? String(FINAL_LIMIT))}` : ITEMS_PATH;
  }
  if (name === "report") {
    const [report, version] = (id ?? "").split("@");
    return `${BOARD_BASE}/reports/${encodeURIComponent(report)}${version ? `?version=${encodeURIComponent(version)}` : ""}`;
  }
  if (name === "notices") return id?.startsWith("before:") ? `${BOARD_BASE}/notices?before=${encodeURIComponent(id.slice("before:".length))}` : `${BOARD_BASE}/notices`;
  return {
    item: `${ITEMS_PATH}/${enc}`, agents: `${BOARD_BASE}/agents`, settings: SETTINGS_PATH,
    settingsHistory: `${SETTINGS_PATH}/history?limit=${encodeURIComponent(id ?? SETTINGS_HISTORY.recent)}`,
    settingsModels: `${SETTINGS_PATH}/models`, devices: `${BOARD_BASE}/nodes`, status: `${BOARD_BASE}/status/checks`,
    reports: `${BOARD_BASE}/reports?item=${enc}`, desk: `${BOARD_BASE}/desk/tree`,
  }[name];
}

export const VIEWS_PATH = `${BOARD_BASE}/desk/views`, VIEW_EDIT_PATH = `${BOARD_BASE}/desk/view/edit`;
export const viewPath = (id: string) => `${BOARD_BASE}/desk/view?${new URLSearchParams({ id })}`;
// Access to one Desk file (#26, docs/api/permissions.yaml).
export const accessPath = (repo: string, path: string) => `${BOARD_BASE}/desk/access?${new URLSearchParams({ repo, path })}`;
export const ACCESS_ALLOW_PATH = `${BOARD_BASE}/desk/access/allow`, ACCESS_REVOKE_PATH = `${BOARD_BASE}/desk/access/revoke`;
export const deskFilePath = (repo: string, path: string) => `${BOARD_BASE}/desk/file?${new URLSearchParams({ repo, path })}`;
export const runFilePath = (run: string, name: string) => `${BOARD_BASE}/runs/${encodeURIComponent(run)}/artifacts/${name.split("/").map(encodeURIComponent).join("/")}`;
