import type { AgentTalkEvent, AgentTalkHistory, Answer, ChangeMessage, DeviceAsk, Item, Items, NewItem, NewTitle, NodeInvite, Notice, NoticeUnread, PushKey, PushRemoveRequest, PushRemoveResult, PushSubscriptionRequest, PushSubscriptionResult, RouteName, Routes, SettingsPatch, SettingsWritten, TalkReferences, TalkRequest } from "../api/client";

import type { AccessCan, AccessRead, AccessWrite } from "../views/access-model";
import type { DeskRef, ViewEdit, ViewEditResult, ViewList, ViewOpen } from "../views/view-model";

export type ReadResult<T> =
  | { readonly kind: "data"; readonly data: T; readonly at: number }
  | { readonly kind: "unchanged"; readonly at: number }
  | { readonly kind: "missing"; readonly at: number }
  | { readonly kind: "failed"; readonly offline: boolean; readonly at: number; readonly denied?: boolean };

export type WriteResult<T> = { readonly ok: true; readonly data: T } | { readonly ok: false; readonly status: number; readonly detail: string | null; readonly code?: string | null };

export type TalkResult<E = AgentTalkEvent> = { readonly ok: true; readonly events: AsyncIterable<E> } | { readonly ok: false; readonly status: number; readonly code: string | null; readonly message?: string | null };

export type AgentTalkResult = TalkResult<AgentTalkEvent>;

export interface ChangeHandlers {
  message(message: ChangeMessage): void;
  closed(refused: boolean): void;
}

export interface ChangeSocket {
  close(): void;
}

export interface Source {
  read<N extends RouteName>(name: N, id?: string): Promise<ReadResult<Routes[N]>>;
  answer(id: string, body: Answer): Promise<WriteResult<Items>>;
  reopen(id: string): Promise<WriteResult<Item>>;
  rename(id: string, body: NewTitle): Promise<WriteResult<Item>>;
  markNoticeRead(id: string): Promise<WriteResult<Notice>>;
  markNoticesRead(through: string): Promise<WriteResult<NoticeUnread>>;
  addItem(body: NewItem): Promise<WriteResult<Item>>;
  talk(id: string, body: TalkRequest, signal?: AbortSignal): Promise<AgentTalkResult>;
  itemTalkHistory(id: string): Promise<ReadResult<AgentTalkHistory>>;
  agentTalk(agent: string, body: TalkRequest, signal?: AbortSignal): Promise<AgentTalkResult>;
  stopAgentTalk(agent: string): Promise<WriteResult<null>>;
  agentTalkHistory(agent: string): Promise<ReadResult<AgentTalkHistory>>;
  talkImage(agent: string, message: string, position: number, signal?: AbortSignal): Promise<ReportImage>;
  talkReferences(agent: string, q: string, signal?: AbortSignal): Promise<ReadResult<TalkReferences>>;
  changes(since: string | null, handlers: ChangeHandlers): ChangeSocket;
  pushKey(): Promise<ReadResult<PushKey>>;
  savePushSubscription(body: PushSubscriptionRequest): Promise<WriteResult<PushSubscriptionResult>>;
  removePushSubscription(body: PushRemoveRequest): Promise<WriteResult<PushRemoveResult>>;
  patchSettings(patch: SettingsPatch, revision: string): Promise<WriteResult<SettingsWritten>>;
  rollbackSettings(revision: string): Promise<WriteResult<SettingsWritten>>;
  signInDevice(name: string, tool: string): Promise<WriteResult<DeviceAsk>>;
  inviteNode(name: string): Promise<WriteResult<NodeInvite>>;
  reportImage(id: string, position: number, signal?: AbortSignal): Promise<ReportImage>;
  picture(path: string, signal?: AbortSignal): Promise<ReportImage>;
  deskFile(repo: string, path: string): Promise<DeskFile>;
  views(): Promise<ViewList>;
  openView(id: string): Promise<ViewOpen>;
  editView(edit: ViewEdit): Promise<ViewEditResult>;
  deskAccess(file: DeskRef): Promise<AccessRead>;
  allowAccess(file: DeskRef, shown: string, agent: string, can: AccessCan): Promise<AccessWrite>;
  revokeAccess(file: DeskRef, agent: string): Promise<AccessWrite>;
  runFile(run: string, name: string): Promise<DeskFile>;
}

export type DeskFile = { readonly ok: true; readonly kind: "bytes"; readonly size: number; readonly blob: Blob } | { readonly ok: true; readonly kind: "large"; readonly size: number; readonly url: string | null } | { readonly ok: false; readonly status: number };
export type ReportImage = { readonly ok: true; readonly url: string; release(): void } | { readonly ok: false; readonly status: number };
export const nowSeconds = () => Date.now() / 1000;
