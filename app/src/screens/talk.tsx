import type { ComponentChildren } from "preact";
import { useContext, useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { type AgentTalkEvent, type AgentTalkHistory, type Item, newMessageId, sentMessageId, type TalkRequest, type ToolStep } from "../api/client";
import type { Source, TalkResult } from "../data/source";
import { readJson, writeJson } from "../data/storage";
import { Markdown, plainLine } from "../markdown";
import { storedTitle } from "../model";
import { type Arrival, flush, type Paced, pace } from "../model/pace";
import { openTodos } from "../model/todos";
import { messageParts, referencesAsSummaries } from "../report/reference";
import { DraftReportCard, ReportCard, reportLinkClick } from "../report/viewer";
import { ViewCard } from "../views/view-route";
import { href, linkClick } from "../router";
import { clock, clockAt } from "../time";
import { ItemCard } from "../ui/card";
import { PanelIcon } from "../ui/icons";
import { AgentMark, agentName, ErrorLine, SeenCtx, useApp, useResize } from "../ui/parts";
import { useOpen, useSideNav } from "../ui/side-nav";
import { SEP, STATE_WORD, STEP_WORD, W } from "../words";
import { DoingLine } from "./doing-line";
import { type Attached, hasAttached, NO_ATTACHED, partsOf, SentAttachments, type Shown, shownOfHistory, shownOfSent } from "./talk-attach";
import { TalkField, TalkSvg } from "./talk-field";
import { useStickToBottom } from "../kit/stick-to-bottom";
import { Glass } from "../kit/glass";
import { keptStep, type StepView, ToolSteps, withStep } from "../kit/steps";

export interface TalkBubble { readonly id: string | null; readonly text: string; readonly open: boolean; readonly ref?: MessageRef; readonly draft?: DraftReport; readonly call?: string; readonly steps?: readonly StepView[]; readonly label?: string; }
export interface DraftReport { readonly call: string; readonly title: string; readonly line: string; }
const OPEN_BUBBLE: TalkBubble = { id: null, text: "", open: true };
const GROUP_GAP_S = 5 * 60, END_PX = 48, PREVIEW_READS = 2, RUNNING_KEY = "r-running", RUNNING_READ_MS = 300;
export const APP_FIRST_LINE = "[LINA app]";

interface Asked { readonly approval: boolean; readonly question: string; readonly content: string; readonly state: "open" | "answered" | "unanswered"; readonly answer: string | null; }
const answerWord = (asked: Asked) => (asked.approval && asked.answer === "approve" ? W.approvalApprove : asked.approval && asked.answer === "reject" ? W.approvalReject : asked.answer);

function AskedCard({ asked }: { asked: Asked }) {
  const answer = answerWord(asked), mark = asked.approval && asked.answer === "reject" ? "declined" : asked.state === "answered" ? "done" : "question";
  return (
    <div class="item-card is-folded" data-testid="talk-answered" role="group" aria-label={answer ? `${asked.question}${SEP}${answer}` : asked.question}>
      <div class="item-card-row"><span class={`item-card-mark is-${mark}`} aria-hidden="true" /><span class="item-card-text"><span class="item-card-title">{asked.question}</span>{answer ? <span class="item-card-answer">{SEP}{answer}</span> : null}</span></div>
    </div>
  );
}

const bubbleAt = (bubbles: readonly TalkBubble[], messageId: string) => {
  const keyed = bubbles.findIndex((b) => b.id !== null && b.id === messageId);
  return keyed >= 0 ? keyed : bubbles.findIndex((b) => b.id === null && !b.draft);
};
const openedAfter = (bubbles: readonly TalkBubble[], next: TalkBubble) => {
  const last = bubbles.at(-1);
  if (!last || last.id !== null || last.text !== "" || last.draft) return [...bubbles, next];
  if (!last.steps?.length) return [...bubbles.slice(0, -1), next];
  // The steps go with the next words; a card that comes first is drawn before them, where the history puts it.
  return next.ref || next.draft ? [...bubbles.slice(0, -1), next, last] : [...bubbles.slice(0, -1), { ...next, steps: last.steps }];
};

export function applyAssistantFrame(bubbles: readonly TalkBubble[], event: AgentTalkEvent): readonly TalkBubble[] {
  if (event.event === "report.card") {
    const { call_id: call, title, line } = event.data, next: TalkBubble = { id: null, text: "", open: true, draft: { call, title, line } };
    return bubbles.some((b) => b.draft?.call === call) ? bubbles.map((b) => (b.draft?.call === call ? next : b)) : openedAfter(bubbles, next);
  }
  if (event.event === "message.started") {
    const { id, ref, kind_label: label } = event.data.message, call = ref?.kind === "report" && "call_id" in event.data ? event.data.call_id : undefined;
    const opened: TalkBubble = { id, text: "", open: true, ...(ref ? { ref } : {}), ...(label ? { label } : {}) };
    return call !== undefined && bubbles.some((b) => b.draft?.call === call) ? bubbles.map((b) => (b.draft?.call === call ? { ...opened, call } : b)) : openedAfter(bubbles, opened);
  }
  if (event.event === "tool.failed") {
    const call = "call_id" in event.data ? event.data.call_id : undefined;
    return call !== undefined && bubbles.some((b) => b.draft?.call === call) ? bubbles.filter((b) => b.draft?.call !== call) : bubbles;
  }
  if (event.event !== "assistant.delta" && event.event !== "assistant.completed") return bubbles;
  const index = bubbleAt(bubbles, event.data.message_id);
  if (index < 0) return bubbles;
  const bubble = bubbles[index], next = event.event === "assistant.delta" ? { ...bubble, text: bubble.text + event.data.delta } : { ...bubble, text: event.data.content, open: false };
  return bubbles.map((each, at) => (at === index ? next : each));
}

const bubblesDone = (bubbles: readonly TalkBubble[]) => bubbles.length > 0 && bubbles.every((b) => !b.open);
const replySettled = (bubbles: readonly TalkBubble[]) => bubblesDone(bubbles) && bubbles.some((b) => !b.ref && !b.draft);
const shownState = (open: boolean, turnState: Sent["state"]): ThreadLine["state"] =>
  turnState === "stopped" ? "stopped" : open && turnState === "streaming" ? "streaming" : turnState === "failed" ? "failed" : "done";

type TalkDelivery = "steered" | "queued" | "duplicate";
const deliveryOf = (event: AgentTalkEvent): TalkDelivery | undefined =>
  event.event === "talk.started" && "delivery" in event.data && (event.data.delivery === "steered" || event.data.delivery === "queued" || event.data.delivery === "duplicate") ? event.data.delivery : undefined;
export const failedLine = (frame: { readonly cause: string; readonly resets_at?: number }) =>
  frame.cause === "limit" && frame.resets_at !== undefined ? W.talkLimitUntil(clockAt(frame.resets_at, Date.now() / 1000)) : (W.talkFailedCause[frame.cause] ?? W.talkFailed);

const TALK_ERR: Record<number, string> = { 429: W.talkBusy, 409: W.talkBusy, 503: W.talkDown, 413: W.talkTooLong, 404: W.notFound, 0: W.offline };
export const talkError = (result: Extract<TalkResult, { ok: false }>) =>
  result.message || (result.code === "unknown_agent" ? W.talkUnknownAgent : result.code === "no_owning_agent" ? W.talkNoAgent : (TALK_ERR[result.status] ?? W.saveFailed));

export interface ThreadLine {
  readonly key: string; readonly mine: boolean; readonly text: string; readonly at: number | null;
  readonly state: "kept" | "sending" | "unsent" | "streaming" | "done" | "failed" | "stopped";
  readonly agent?: string; readonly id?: string; readonly ref?: MessageRef; readonly draft?: DraftReport;
  readonly asked?: Asked; readonly pace?: { readonly key: string; readonly ready: boolean }; readonly arrived?: boolean;
  readonly steps?: readonly StepView[]; readonly label?: string; readonly attached?: readonly Shown[];
}
type MessageRef = NonNullable<AgentTalkHistory["messages"][number]["ref"]>;
export type ThreadPart =
  | { readonly kind: "day"; readonly key: string; readonly label: string }
  | { readonly kind: "group"; readonly key: string; readonly mine: boolean; readonly agent: string | undefined; readonly lines: readonly ThreadLine[]; readonly at: number | null }
  | { readonly kind: "card"; readonly key: string; readonly line: ThreadLine & { readonly ref: MessageRef } }
  | { readonly kind: "asked"; readonly key: string; readonly line: ThreadLine; readonly asked: Asked }
  | { readonly kind: "draft"; readonly key: string; readonly line: ThreadLine; readonly draft: DraftReport };

const dayOf = (seconds: number) => new Date(seconds * 1000).toDateString();
function dayWord(at: number, now: number): string {
  if (dayOf(at) === dayOf(now)) return W.today;
  if (dayOf(at) === dayOf(now - 86_400)) return W.yesterday;
  const date = new Date(at * 1000);
  return W.talkDate(date.getMonth() + 1, date.getDate(), date.getFullYear() === new Date(now * 1000).getFullYear() ? null : date.getFullYear());
}
const drawnAsCard = (line: ThreadLine): line is ThreadLine & { readonly ref: MessageRef } => line.ref !== undefined && !(line.mine && line.text.trim());

export function lapsedInPlace(lines: readonly ThreadLine[], itemOf: (id: string) => Item | undefined): readonly ThreadLine[] {
  const taken = new Map<number, string>(), closed = new Set<number>(), moved = new Set<number>();
  lines.forEach((line, index) => {
    if (!drawnAsCard(line) || line.ref.kind !== "item") return;
    const item = itemOf(line.ref.id);
    if (item && item.kind !== "todo") return;
    const itemTitle = item ? storedTitle(item.title) : null;
    const open = lines.flatMap((each, at) => (at >= index || taken.has(at) || closed.has(at) || !each.asked ? [] : itemTitle ? (storedTitle(each.asked.content) === itemTitle ? [at] : []) : (each.asked.state === "answered" && line.mine ? [at] : [])));
    const asked = open.find((at) => lines[at].asked?.state !== "answered") ?? (!item || !item.on_person ? open[0] : undefined) ?? -1;
    if (asked < 0) return;
    // A question that went ahead on its recommendation is drawn as its card, still answerable, and so is one whose card
    // holds another answer than the history kept, the person's correction of that default (lina#709).
    const live = item?.kind === "todo" && !item.todo.approval && (item.todo.went_ahead || (item.todo.answer !== null && item.todo.answer !== lines[asked].asked?.answer));
    if (lines[asked].asked?.state === "answered" && !live) closed.add(asked); else taken.set(asked, line.ref.id);
    moved.add(index);
  });
  return lines.flatMap((line, index): ThreadLine[] => {
    if (moved.has(index)) return [];
    const id = taken.get(index);
    return id === undefined ? [line] : [{ key: line.key, mine: false, text: "", at: line.at, state: "kept", ...(line.agent ? { agent: line.agent } : {}), ref: { kind: "item", id } }];
  });
}

export function threadOf(lines: readonly ThreadLine[], now: number): ThreadPart[] {
  const parts: ThreadPart[] = [];
  let day: string | null = null, group: { kind: "group"; key: string; mine: boolean; agent: string | undefined; lines: ThreadLine[]; at: number | null } | null = null;
  for (const line of lines) {
    if (line.at !== null && dayOf(line.at) !== day) { day = dayOf(line.at); parts.push({ kind: "day", key: `day-${line.key}`, label: dayWord(line.at, now) }); group = null; }
    if (line.asked || line.draft || drawnAsCard(line)) {
      parts.push(line.asked ? { kind: "asked", key: `asked-${line.key}`, line, asked: line.asked } : line.draft ? { kind: "draft", key: `draft-${line.key}`, line, draft: line.draft } : { kind: "card", key: `card-${line.key}`, line: line as ThreadLine & { readonly ref: MessageRef } });
      group = null; continue;
    }
    if (line.mine && !line.text && !line.attached?.length) { group = null; continue; }
    if (!group || group.mine !== line.mine || group.agent !== line.agent || (line.at !== null && group.at !== null && line.at - group.at > GROUP_GAP_S)) {
      parts.push((group = { kind: "group", key: `group-${line.key}`, mine: line.mine, agent: line.agent, lines: [], at: null }));
    }
    group.lines.push(line); group.at = line.at ?? group.at;
  }
  return parts;
}

function scrollerOf(element: Element): HTMLElement {
  for (let parent = element.parentElement; parent; parent = parent.parentElement) {
    const overflow = getComputedStyle(parent).overflowY;
    if (overflow === "auto" || overflow === "scroll") return parent;
  }
  return (document.scrollingElement as HTMLElement | null) ?? document.documentElement;
}
const atBottom = (scroller: HTMLElement) => scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight <= END_PX;
const scrollerEdge = (scroller: HTMLElement) => (scroller === document.scrollingElement ? 0 : scroller.getBoundingClientRect().top);

// The kind of request the agent took on, above what it committed to; display only (docs/design/cards.md, Kind label).
const KindLabel = ({ text }: { text: string }) => <span class="kind-label" data-testid="kind-label">{text}</span>;

function AgentLine({ text, streaming, steps }: { text: string; streaming: boolean; steps?: readonly StepView[] }) {
  const open = useOpen(), parts = messageParts(text).filter((part) => streaming || part.kind !== "text" || part.text);
  const typing = streaming ? <span class="talk-typing" role="img" aria-label={W.replying} data-testid="talk-live"><span /><span /><span /></span> : null;
  const last = parts.at(-1);
  return (
    <>
      {steps?.length ? <ToolSteps steps={steps} /> : null}
      {parts.map((part, index) => part.kind === "report" ? <ReportCard key={index} id={part.reference.id} reference={part.reference} /> : (
        <div key={index} class="talk-bubble" onClick={(event) => reportLinkClick(event, open)}><Markdown text={part.text} />{part === last ? typing : null}</div>
      ))}
      {typing && last?.kind !== "text" ? <div class="talk-bubble">{typing}</div> : null}
    </>
  );
}

function Thread({ lines, agent, after, mark, inPage = false, onResend }: { lines: readonly ThreadLine[]; agent: string | null; after?: { readonly key: string; readonly line: ComponentChildren }; mark?: string; inPage?: boolean; onResend?: (key: string) => void }) {
  const { model, now, store } = useApp(), list = useRef<HTMLOListElement>(null), atEnd = useRef(true), lastTop = useRef(0);
  const seen = useRef<{ lines: readonly ThreadLine[]; lastMine: string | null }>({ lines: [], lastMine: null });
  const topMessage = useRef<{ element: Element; gap: number } | null>(null), [away, setAway] = useState(false), [unseen, setUnseen] = useState(0);
  const name = agentName(model, agent) || "", listed = store.listed(), itemOf = (id: string) => listed.find((row) => row.id === id) ?? store.get("item", id);
  const pin = (scroller: HTMLElement) => { scroller.scrollTop = scroller.scrollHeight; lastTop.current = scroller.scrollTop; };
  // When new words show at the end while the owner is there, the ported use-stick-to-bottom's spring carries the window
  // down to them; reading up stops it. The window decides when to follow, as before: the kit only moves it. Opening the
  // chat, the owner's own message, a card and the button back to the latest move at once.
  const follow = useStickToBottom({ initial: "instant", resize: "smooth", followResize: false }), springing = useRef(false);
  useLayoutEffect(() => {
    if (!list.current) return;
    follow.scrollRef(scrollerOf(list.current)); follow.contentRef(list.current);
    return () => { follow.stopScroll(); follow.scrollRef(null); follow.contentRef(null); };
  }, []);
  const toEnd = () => { const scroller = list.current && scrollerOf(list.current); springing.current = false; if (scroller) pin(scroller); atEnd.current = true; setAway(false); setUnseen(0); };
  const noteTop = () => {
    const scroller = list.current && scrollerOf(list.current);
    if (!scroller || !list.current) return;
    const edge = scrollerEdge(scroller), el = [...list.current.children].find((child) => child.getBoundingClientRect().bottom > edge + 1);
    topMessage.current = el ? { element: el, gap: el.getBoundingClientRect().top - edge } : null;
  };
  // Where the owner has scrolled, read from the scroller itself: a size change can be handled before the scroll event
  // that moved it, and must not take the old place for the owner's (lina#745).
  const moved = (scroller: HTMLElement) => {
    noteTop();
    const up = scroller.scrollTop < lastTop.current, end = atBottom(scroller);
    lastTop.current = scroller.scrollTop;
    if (up) { follow.stopScroll(); springing.current = false; }
    if (!end && !up) return;
    atEnd.current = end; setAway(!end); if (end) setUnseen(0);
  };
  useEffect(() => {
    const scrolled = (event: Event) => {
      const scroller = list.current && scrollerOf(list.current);
      if (!scroller || (event.target === document ? document.scrollingElement : event.target) !== scroller) return;
      moved(scroller);
    };
    document.addEventListener("scroll", scrolled, true);
    return () => document.removeEventListener("scroll", scrolled, true);
  }, []);
  useResize(() => {
    const scroller = list.current && scrollerOf(list.current);
    return scroller ? [scroller, list.current, list.current?.closest(".agent-talk")?.querySelector(".agent-talk-form")] : [];
  }, () => {
    const scroller = list.current && scrollerOf(list.current);
    if (!scroller || !seen.current.lines.length) return;
    // Only a move up counts as the owner reading up: a move down is the layout's, and the anchor below brings it back.
    if (scroller.scrollTop < lastTop.current) moved(scroller);
    if (atEnd.current && !springing.current) pin(scroller);
    else if (topMessage.current?.element.isConnected) scroller.scrollTop += topMessage.current.element.getBoundingClientRect().top - scrollerEdge(scroller) - topMessage.current.gap;
  });
  // Lines already drawn when the window opens never play an arrival; only a line that arrives while it is open does.
  const opened = useRef<ReadonlySet<string> | null>(null);
  if (opened.current === null && lines.length) opened.current = new Set(lines.map((line) => line.key));
  const fresh = (line: ThreadLine) => line.arrived === true && opened.current !== null && !opened.current.has(line.key);
  const last = lines.at(-1);
  let lastMine: string | null = null;
  for (const line of lines) if (line.mine && line.state !== "kept") lastMine = line.key;
  useLayoutEffect(() => {
    const before = seen.current;
    seen.current = { lines, lastMine };
    if (!lines.length) return;
    if (inPage && before.lines.length === 0 && lastMine === null) atEnd.current = false;
    else if (atEnd.current && smoothly() && last && fresh(last) && wordsCame(before.lines, lines)) {
      springing.current = true; setUnseen(0);
      void Promise.resolve(follow.scrollToBottom("smooth")).finally(() => { springing.current = false; });
    }
    else if (before.lines.length === 0 || (lastMine !== null && lastMine !== before.lastMine) || atEnd.current) toEnd();
    else { const arrived = arrivedAfter(before.lines, lines); if (arrived) setUnseen((c) => c + arrived); }
    // A card that takes the typing bubble's place keeps its key and has no words: its ref is what changed (lina-app#474).
  }, [lines.length, last?.key, last?.text, last?.ref?.id, last?.draft, lastMine]);
  useLayoutEffect(() => { if (!atEnd.current) noteTop(); }, [lines.length, last?.key, last?.text, last?.ref?.id]);
  // The newest approval of this chat still waiting on the owner leaves its place in the thread and docks above the
  // composer, whatever came after it; answered, it is drawn where it was asked again (docs/design/chat.md).
  const parts = threadOf(lapsedInPlace(lines, itemOf), now);
  const waiting = parts.flatMap((part) => {
    if (part.kind !== "card" || part.line.ref.kind !== "item") return [];
    const item = itemOf(part.line.ref.id);
    return item?.kind === "todo" && item.todo.approval && openTodos([item]).length ? [{ item, label: part.line.label }] : [];
  }).sort((a, b) => b.item.since - a.item.since || (a.item.id < b.item.id ? 1 : -1))[0];
  const docked = waiting?.item.id;
  const dock = useRef<HTMLDivElement>(null);
  // On a phone the button back to the latest sits above the docked card, so the window knows its height.
  useLayoutEffect(() => {
    const host = list.current?.closest<HTMLElement>(".agent-talk");
    host?.style.setProperty("--chat-docked", dock.current ? `${dock.current.getBoundingClientRect().height + 16}px` : "0px");
  });
  const marked = useRef<string | null>(null);
  useLayoutEffect(() => {
    if (!mark) marked.current = null;
    if (!mark || marked.current === mark) return;
    const card = [...(list.current?.parentElement?.querySelectorAll<HTMLElement>("[data-item]") ?? [])].find((each) => each.dataset.item === mark);
    if (!card) return;
    marked.current = mark; card.scrollIntoView?.({ block: "center" });
    const scroller = list.current && scrollerOf(list.current);
    if (scroller) { atEnd.current = atBottom(scroller); setAway(!atEnd.current); }
    card.classList.remove("is-marked"); void card.offsetWidth; card.classList.add("is-marked");
  }, [mark, lines.length]);
  return (
    <>
      <ol class="talk" aria-label={W.talk} ref={list}>
        {parts.map((part) => {
          if (part.kind === "day") return <li key={part.key} class="talk-day" data-testid="talk-day"><span>{part.label}</span></li>;
          if (part.kind === "card" && part.line.ref.kind === "item" && part.line.ref.id === docked) return null;
          if (part.kind !== "group") {
            const arrived = part.kind !== "asked" && fresh(part.line) ? " is-arrived" : "";
            const body = part.kind === "asked" ? <AskedCard asked={part.asked} /> : part.kind === "draft" ? <DraftReportCard title={part.draft.title} line={part.draft.line} agent={part.line.agent ?? agent ?? undefined} /> : part.line.ref.kind === "item" ? <ItemCard id={part.line.ref.id} /> : part.line.ref.kind === "view" ? <ViewCard id={part.line.ref.id} title={part.line.ref.title} line={part.line.text} /> : <ReportCard id={part.line.ref.id} action={part.line.text} />;
            return <li key={part.key} class={`talk-card${arrived}`}>{part.line.label ? <KindLabel text={part.line.label} /> : null}{body}</li>;
          }
          return (
            <li key={part.key} class={`talk-group ${part.mine ? "is-mine" : "is-agent"}`} data-testid="talk-group">
              {!part.mine && <AgentMark id={part.agent ?? agent} />}
              <div class="talk-lines">
                {!part.mine && <span class="talk-name" data-testid="talk-name">{part.agent ? agentName(model, part.agent) : name}</span>}
                {part.lines.map((line) => line.mine ? (
                  <div key={line.key} class="talk-turn is-mine" data-testid="talk-mine" data-state={line.state === "sending" || line.state === "stopped" || line.state === "unsent" ? line.state : undefined} role={line.state === "unsent" ? "group" : undefined} aria-label={line.state === "unsent" ? W.talkUnsentTurn : undefined}>
                    {line.text ? <div class="talk-bubble">{line.text}</div> : null}
                    {line.attached?.length ? <SentAttachments agent={agent} shown={line.attached} /> : null}
                    {line.state === "unsent" && <div class="talk-unsent" data-testid="talk-unsent"><span class="sub">{W.talkUnsent}</span><button type="button" class="text-button" data-testid="talk-resend" onClick={() => onResend?.(line.key)}>{W.talkResend}</button></div>}
                    {line.state === "stopped" && <span class="sub" data-testid="talk-stopped-turn">{STATE_WORD.stopped}</span>}
                  </div>
                ) : (
                  <div key={line.key} class={`talk-turn is-agent${fresh(line) ? " is-arrived" : ""}`} data-testid="talk-reply" aria-busy={line.state === "streaming" ? "true" : undefined}>
                    {line.label ? <KindLabel text={line.label} /> : null}
                    <AgentLine text={line.text} streaming={line.state === "streaming"} steps={line.steps} />
                  </div>
                ))}
                {part.at !== null && <time class="talk-time" data-testid="talk-time" dateTime={new Date(part.at * 1000).toISOString()}>{clock(part.at)}</time>}
                {after && part.lines.some((line) => line.key === after.key) ? after.line : null}
              </div>
            </li>
          );
        })}
      </ol>
      {docked ? <div class="talk-dock" ref={dock} data-testid="talk-dock">{waiting?.label ? <KindLabel text={waiting.label} /> : null}<ItemCard id={docked} docked /></div> : null}
      {away ? <div class="talk-jump-bar"><button type="button" class="talk-jump" data-testid="talk-jump" aria-label={W.toLatest(unseen)} onClick={toEnd}><TalkSvg d="M12 5v14M5 12l7 7 7-7" />{unseen ? <span class="talk-jump-count">{unseen}</span> : null}</button></div> : null}
    </>
  );
}

// The same lines as before, only the last one has more words that arrived while the window was open: a reply's words
// showing at the end. What the window draws as it opens is not one of them.
const wordsCame = (before: readonly ThreadLine[], lines: readonly ThreadLine[]) =>
  before.length === lines.length && before.at(-1)?.key === lines.at(-1)?.key && !lines.at(-1)?.mine &&
  (lines.at(-1)?.text.length ?? 0) > (before.at(-1)?.text.length ?? 0);
// The spring needs animation frames and a real layout; jsdom has neither, and there the window pins at once.
const smoothly = () => typeof ResizeObserver === "function" && typeof matchMedia === "function" && !matchMedia("(prefers-reduced-motion: reduce)").matches;

function arrivedAfter(before: readonly ThreadLine[], lines: readonly ThreadLine[]): number {
  const same: ((line: ThreadLine, old: ThreadLine) => boolean)[] = [(a, b) => a.key === b.key, (a, b) => b.id !== undefined && a.id === b.id, (a, b) => a.mine === b.mine && a.text === b.text];
  for (let back = before.length - 1; back >= 0; back -= 1) {
    for (const match of same) for (let at = lines.length - 1; at >= 0; at -= 1) if (match(lines[at], before[back])) return lines.length - 1 - at;
  }
  return 0;
}

const ownText = (content: string) => content.replace(/^\[LINA app\][^\n]*\n*/, "");
/** What a user entry says: the forwarded text with its source, else the words the owner typed (`text`, which holds nothing the core added), else the content without its first line. Never the quoted block the model reads. */
export const userText = (m: AgentTalkHistory["messages"][number]) => m.forwarded ? m.forwarded.map((f) => `${W.forwardedFrom(f.from)}\n${f.text}`).join("\n\n") : (m.text ?? ownText(m.content));
const firstLine = (text: string) => text.split("\n").map((line) => line.trim()).find(Boolean) ?? "";
const lastLineWatchers = new Set<() => void>(), tellRows = () => { for (const w of lastLineWatchers) w(); };
function useLastLineRedraw(): void {
  const [, redraw] = useState(0), bump = () => redraw((c) => c + 1);
  useEffect(() => { lastLineWatchers.add(bump); return () => void lastLineWatchers.delete(bump); }, []);
}
function keepHistoryGoing(source: Source, agent: string, going: boolean) {
  const box = outbox(source, agent);
  if (box.historyGoing !== going) { box.historyGoing = going; tellRows(); }
}
function keepLastLine(source: Source, agent: string, line: string | undefined, fromWindow = false) {
  const box = outbox(source, agent);
  if (!fromWindow) {
    box.revision += 1;
    if (box.window) { box.heldLine = line; box.hasHeld = true; return; }
    box.hasHeld = false;
  }
  box.lastLine = line; tellRows();
}
function releaseHeld(source: Source, agent: string) {
  const box = outbox(source, agent);
  if (box.hasHeld) { box.hasHeld = false; box.lastLine = box.heldLine; }
  tellRows();
}
function lastLineOf(history: AgentTalkHistory, brokenOff: readonly string[] = []): string {
  for (let at = history.messages.length - 1; at >= 0; at -= 1) {
    const m = history.messages[at];
    if ((m.ref && !m.content.trim()) || m.role === "approval") continue;
    if (m.role !== "user") return plainLine(referencesAsSummaries(m.content));
    if (brokenOff.includes(userText(m))) return firstLine(userText(m));
  }
  return "";
}

const previewQueues = new WeakMap<Source, { reading: number; waiting: (() => void)[] }>();
function queuePreviewRead(source: Source, read: () => Promise<unknown>): () => void {
  let reads = previewQueues.get(source);
  if (!reads) previewQueues.set(source, (reads = { reading: 0, waiting: [] }));
  const run = () => { reads!.reading += 1; void read().finally(() => { reads!.reading -= 1; reads!.waiting.shift()?.(); }); };
  if (reads.reading < PREVIEW_READS) { run(); return () => undefined; }
  reads.waiting.push(run);
  return () => { const at = reads!.waiting.indexOf(run); if (at >= 0) reads!.waiting.splice(at, 1); };
}

export const TalkNameLine = ({ name, nameClass, waiting, running = false }: { name: string; nameClass: string; waiting: boolean; running?: boolean }) => (
  <span class="talk-name-line" data-testid="talk-name-line">
    <span class={`${nameClass} one-line`}>{name}</span>
    {running ? <span class="talk-running" data-testid="talk-running" role="img" aria-label={STATE_WORD.in_progress} /> : null}
    {waiting ? <span class="talk-wait" data-testid="talk-wait" aria-hidden="true" /> : null}
  </span>
);

const boxGoing = (box: Outbox, ignoreOpenWindow = false) =>
  !(ignoreOpenWindow && box.window) && (box.turns.some((t) => t.state === "sending" || t.state === "streaming" || t.state === "queued") || (!outboxOwns(box.turns) && box.historyGoing));

export function TalkPreview({ agent, unseen = false }: { agent: string; unseen?: boolean }) {
  const { store } = useApp(), changes = store.talkChanges(agent);
  useLastLineRedraw();
  useEffect(() => {
    let live = true;
    const drop = queuePreviewRead(store.source, () => {
      const revision = outbox(store.source, agent).revision;
      return store.source.agentTalkHistory(agent).then((result) => {
        if (!live || result.kind !== "data" || outbox(store.source, agent).revision !== revision) return;
        const brokenOff = outbox(store.source, agent).turns.filter((t) => t.state === "failed").map((t) => t.message);
        const flight = historyFlight(result.data);
        keepHistoryGoing(store.source, agent, flight.streaming || flight.queued);
        keepLastLine(store.source, agent, lastLineOf(result.data, brokenOff));
      });
    });
    return () => { live = false; drop(); };
  }, [agent, store, changes]);
  const box = outbox(store.source, agent), text = boxGoing(box, true) ? doingWord(box.turns) : box.lastLine;
  if (!text && !unseen) return null;
  return <span class="talk-preview-line">{text && <span class="sub one-line talk-preview" data-testid="talk-preview">{text}</span>}{unseen && <span class="talk-unseen" data-testid="talk-unseen" aria-hidden="true" />}</span>;
}

export function useTurnWord(agent: string): string | null {
  const { store } = useApp(), box = outbox(store.source, agent);
  useLastLineRedraw();
  return boxGoing(box) ? doingWord(box.turns) : null;
}

interface HistoryFlight { readonly streaming: boolean; readonly queued: boolean; }
const NO_FLIGHT: HistoryFlight = { streaming: false, queued: false };
// A message nobody answered holds no turn of this page: what the core runs for it shows from the history.
const outboxOwns = (turns: readonly { state: string; bubbles: readonly unknown[] }[]) => turns.some((t) => (t.state !== "done" && t.state !== "unsent") || t.bubbles.length > 0);
function historyFlight(history: AgentTalkHistory): HistoryFlight {
  let streaming = false, queued = false;
  for (const m of history.messages) if (m.role === "user") { if (m.state === "running") streaming = true; else if (m.state === "queued") queued = true; }
  return { streaming, queued };
}

export function keptLines(history: AgentTalkHistory): ThreadLine[] {
  const lines = history.messages.map((m, index): ThreadLine => {
    const id = typeof m.id === "string" ? { id: m.id } : {};
    if (m.answers) return { key: `h${index}`, mine: true, text: "", at: m.timestamp, state: "kept", ...id, ref: { kind: "item", id: m.answers } };
    const words = m.role === "approval" ? m.words?.text ?? (m.target || W.approvalAsked) : m.content;
    const asked: Asked | null = m.question && (m.role === "clarify" || m.role === "approval") ? { approval: m.role === "approval", question: words, content: m.content, state: m.question.state, answer: m.question.answer } : null;
    const steps = m.role === "assistant" && m.tools?.length ? { steps: m.tools.map(keptStep) } : {};
    const label = m.role !== "user" && m.kind_label ? { label: m.kind_label } : {};
    const shown = m.role === "user" ? shownOfHistory(m) : [], attached = shown.length ? { attached: shown } : {};
    return { key: `h${index}`, mine: m.role === "user", text: m.role === "user" ? userText(m) : words, at: m.timestamp, state: m.role === "user" && m.state === "interrupted" ? "stopped" : "kept", ...id, ...(m.ref ? { ref: m.ref } : {}), ...(asked ? { asked } : {}), ...steps, ...label, ...attached };
  });
  const carded = new Set(lines.flatMap((line, i) => (!history.messages[i].answers && drawnAsCard(line) && line.ref.kind === "item" ? [line.ref.id] : [])));
  const kept = lines.map((line, i) => {
    if (!history.messages[i].answers || !line.ref || !carded.has(line.ref.id)) return line;
    const { ref: _shown, ...answer } = line;
    return answer;
  });
  return withRunningReply(kept, history);
}

function insertAtRunning(lines: ThreadLine[], history: AgentTalkHistory, extra: readonly ThreadLine[]): ThreadLine[] {
  let at = lines.length;
  for (let i = history.messages.length - 1; i >= 0; i -= 1) {
    if (history.messages[i].role === "user" && history.messages[i].state === "running") {
      at = i + 1;
      while (at < lines.length && !lines[at].mine) at += 1;
      break;
    }
  }
  return [...lines.slice(0, at), ...extra, ...lines.slice(at)];
}

function withRunningReply(lines: ThreadLine[], history: AgentTalkHistory): ThreadLine[] {
  const seen = new Set(lines.flatMap((l) => (l.id === undefined ? [] : [l.id]))), pending = (history.reply ?? []).filter((item) => item.content !== "" && !seen.has(item.id));
  if (!pending.length && !historyFlight(history).streaming) return lines;
  return insertAtRunning(lines, history, pending.length ? pending.map((i) => ({ key: `r-${i.id}`, mine: false, text: i.content, at: null, state: "streaming", id: i.id })) : [{ key: RUNNING_KEY, mine: false, text: "", at: null, state: "streaming" }]);
}

function withKeptDraft(lines: ThreadLine[], history: AgentTalkHistory, agent: string): ThreadLine[] {
  const kept = keptDraft(agent);
  if (!kept) return lines;
  if (!historyFlight(history).streaming || lines.some((l) => !l.mine && l.ref?.kind === "report" && l.at !== null && l.at >= kept.at)) { keepDraft(agent, null); return lines; }
  const { at: _since, ...draft } = kept;
  return insertAtRunning(lines, history, [{ key: `d-${draft.call}`, mine: false, text: "", at: null, state: "streaming", draft }]);
}

const drawsOwnDraft = (turns: readonly Sent[]) => turns.some((t) => t.state === "streaming" || t.bubbles.some((b) => b.draft));

export interface Sent {
  readonly key: string; readonly message: string; readonly attached?: Attached; error?: string; bubbles: readonly TalkBubble[];
  state: "sending" | "unsent" | "streaming" | "queued" | "done" | "failed" | "stopped"; id: string | null;
  readonly after: string | null; readonly prior: string | null; readonly base: number | null; from: number | null;
  readonly at: number; replyAt: number; told: boolean; replyTaken?: boolean;
  tools?: readonly { readonly call: string; readonly step: string }[]; restored?: boolean;
  /** The body this message posts, with the id made once for it. A send again posts it unchanged; only a refused id is replaced. */
  request?: TalkRequest;
}
interface TalkWindow { redraw(): void; failed(line?: string): void; reread(): void; refused(error: string, message: string, attached: Attached): void; }
interface Outbox { readonly turns: Sent[]; window: TalkWindow | null; known: number | null; last: string | null; started: number; applied: number; refusal: { readonly line: string; readonly message: string; readonly attached: Attached } | null; lastLine?: string; heldLine?: string; hasHeld: boolean; historyGoing: boolean; revision: number; }
const outboxes = new WeakMap<Source, Map<string, Outbox>>(), replyFor = new WeakMap<Sent, Sent>(), liveOwner = new WeakMap<Sent, Sent>(), handedOff = new WeakSet<Sent>();
let sentKeys = 0;

interface KeptSteer { readonly id: string; readonly message: string; readonly at: number; }
type KeptDraft = DraftReport & { readonly at: number };
const keptSteers = (agent: string) => readJson<KeptSteer[]>("session", `lina-app:steers:${agent}`, []);
const keepSteers = (agent: string, steers: readonly KeptSteer[]) => writeJson("session", `lina-app:steers:${agent}`, steers.length ? steers : null);
const draftKey = (agent: string) => `lina-app:report-draft:${agent}`, keptDraft = (agent: string) => readJson<KeptDraft | null>("session", draftKey(agent), null), keepDraft = (agent: string, draft: KeptDraft | null) => writeJson("session", draftKey(agent), draft);

function keepDraftFrame(agent: string, event: AgentTalkEvent) {
  const kept = keptDraft(agent);
  if (event.event === "report.card") { const { call_id: call, title, line, ts } = event.data; keepDraft(agent, { call, title, line, at: kept?.call === call ? kept.at : ts }); }
  else if (kept && (event.event === "message.started" || event.event === "tool.failed") && "call_id" in event.data && event.data.call_id === kept.call) keepDraft(agent, null);
}
function dropDrafts(agent: string, turns: readonly (Sent | undefined)[]) {
  const kept = keptDraft(agent);
  for (const turn of turns) if (turn) { if (kept && turn.bubbles.some((b) => b.draft?.call === kept.call)) keepDraft(agent, null); turn.bubbles = turn.bubbles.filter((b) => !b.draft); }
}

function outbox(source: Source, agent: string): Outbox {
  let agents = outboxes.get(source);
  if (!agents) outboxes.set(source, (agents = new Map()));
  let box = agents.get(agent);
  if (!box) {
    const turns = keptSteers(agent).map((s): Sent => ({ key: `t${++sentKeys}`, message: s.message, bubbles: [], state: "done", id: s.id, after: null, prior: null, base: null, from: null, at: s.at, replyAt: s.at, told: true, restored: true }));
    agents.set(agent, (box = { turns, window: null, known: null, last: null, started: 0, applied: 0, refusal: null, hasHeld: false, historyGoing: false, revision: 0 }));
  }
  return box;
}

function bubbleLine(turn: Sent, bubble: TalkBubble, index: number): ThreadLine {
  const pace = turn.state === "stopped" || turn.state === "failed" ? {} : { pace: { key: `${turn.key}:${bubble.draft?.call ?? bubble.call ?? bubble.id ?? index}`, ready: !bubble.open || bubble.draft !== undefined || index < turn.bubbles.length - 1 } };
  return { key: turn.bubbles.length === 1 ? turn.key : `${turn.key}-${bubble.id ?? index}`, mine: false, text: bubble.text, at: turn.replyAt, state: shownState(bubble.open, turn.state), ...(bubble.ref ? { ref: bubble.ref } : {}), ...(bubble.draft ? { draft: bubble.draft } : {}), ...(bubble.steps?.length ? { steps: bubble.steps } : {}), ...(bubble.label ? { label: bubble.label } : {}), ...pace };
}
const mineKey = (turn: Sent) => `${turn.key}-mine`;
function sentLines(turn: Sent): ThreadLine[] {
  const shown = turn.attached ? shownOfSent(turn.attached) : [];
  const mine: ThreadLine = { key: mineKey(turn), mine: true, text: turn.message, at: turn.at, state: turn.state === "sending" || turn.state === "unsent" || turn.state === "stopped" ? turn.state : "done", ...(shown.length ? { attached: shown } : {}) };
  return turn.state === "sending" ? [mine] : [mine, ...turn.bubbles.map((b, i) => bubbleLine(turn, b, i))];
}

function assistantRun(kept: readonly ThreadLine[], from: number, used: ReadonlySet<number>, opened: ReadonlySet<string>): number[] {
  const indexes: number[] = [];
  for (let i = from; i < kept.length; i += 1) {
    const line = kept[i];
    if (line.mine || used.has(i)) break;
    if (!line.ref || (line.id !== undefined && opened.has(line.id))) indexes.push(i);
  }
  return indexes;
}

const openedIds = (turn: Sent) => new Set(turn.bubbles.flatMap((b) => (b.id ? [b.id] : [])));
function holdOf(kept: readonly ThreadLine[], read: number, turn: Sent, used: ReadonlySet<number>): readonly number[] | null {
  if (turn.id !== null && kept.some((l) => l.id !== undefined)) {
    const own = kept.findIndex((l, i) => l.id === turn.id && !used.has(i));
    return own < 0 ? null : [own, ...assistantRun(kept, own + 1, used, openedIds(turn))];
  }
  if (turn.from === null || read < turn.from) return null;
  for (let own = kept.length - 1; own >= (turn.base ?? 0); own -= 1) {
    const line = kept[own], answer = kept[own + 1];
    if (!used.has(own) && line.mine && line.text === turn.message && !(answer && !answer.mine && used.has(own + 1))) return [own, ...assistantRun(kept, own + 1, used, openedIds(turn))];
  }
  return null;
}

const unsure = (kept: readonly ThreadLine[], read: number, turn: Sent) => turn.base === null && turn.from !== null && read < turn.from && kept.some((l) => l.mine && l.text === turn.message);
function placeOf(kept: readonly ThreadLine[], turn: Sent, held: readonly number[] | undefined): number | null {
  if (held) return turn.id !== null ? held[0] : null;
  if ((turn.state !== "failed" && turn.state !== "unsent") || turn.base === null) return null;
  const anchor = turn.after === null ? (turn.base === 0 ? 0 : null) : kept.findIndex((l) => l.id === turn.after) + 1 || null, prior = turn.prior === null ? -1 : kept.findIndex((l) => l.id === turn.prior);
  if (prior < 0) return anchor;
  let end = prior + 1;
  while (end < kept.length && !kept[end].mine) end += 1;
  return Math.max(anchor ?? 0, end);
}

export function withTurns(kept: readonly ThreadLine[], read: number, turns: readonly Sent[], pacing: (turn: Sent) => boolean = () => false): { readonly lines: ThreadLine[]; readonly confirmed: Sent[] } {
  const used = new Set<number>(), left = new Set<number>(), confirmed: Sent[] = [], holds = new Map<Sent, readonly number[]>();
  for (let at = turns.length - 1; at >= 0; at -= 1) {
    const turn = turns[at], held = holdOf(kept, read, turn, used);
    if (!held) continue;
    for (const index of held) used.add(index);
    const assistants = held.slice(1).filter((i) => !kept[i].asked && kept[i].key !== RUNNING_KEY).length;
    for (const index of held) if (kept[index].key === RUNNING_KEY) left.add(index);
    const settled = turn.state !== "sending" && turn.state !== "streaming" && turn.state !== "queued" && turn.state !== "stopped";
    if (settled && assistants >= turn.bubbles.length && (assistants > 0 || turn.replyTaken === true) && !pacing(turn)) confirmed.push(turn);
    else { for (const index of held) left.add(index); holds.set(turn, held); }
  }
  const ids = kept.some((l) => l.id !== undefined), drawn: { turn: Sent; at: number }[] = [];
  let floor = 0;
  for (const turn of turns) {
    if (confirmed.includes(turn)) continue;
    const held = holds.get(turn), own = (ids ? placeOf(kept, turn, held) : null) ?? kept.length, at = held ? own : Math.max(own, floor);
    drawn.push({ turn, at });
    floor = Math.max(floor, held ? held[held.length - 1] + 1 : at);
  }
  const sentAt = (index: number) => drawn.filter((e) => e.at === index).flatMap((e) => sentLines(e.turn));
  return { lines: [...kept.flatMap((line, index) => [...sentAt(index), ...(left.has(index) ? [] : [line])]), ...sentAt(kept.length)], confirmed };
}

const arrivalsOf = (lines: readonly ThreadLine[]): Arrival[] => lines.flatMap((l): Arrival[] => (l.pace ? [{ key: l.pace.key, ready: l.pace.ready, size: l.text.length }] : []));
function pacedLines(lines: readonly ThreadLine[], queue: readonly Arrival[], shown: ReadonlySet<string>, atOpen: ReadonlySet<string>): ThreadLine[] {
  let typing = false;
  const drawn = lines.flatMap((line): ThreadLine[] => {
    if (line.pace === undefined) return [line];
    if (shown.has(line.pace.key)) return [{ ...line, state: line.state === "streaming" ? "done" : line.state, ...(atOpen.has(line.pace.key) ? {} : { arrived: true }) }];
    if (typing) return [];
    typing = true;
    // Words wait for their turn to show; the steps before them are what the agent is doing now and show at once.
    return [{ key: line.key, mine: false, text: "", at: line.at, state: "streaming", ...(line.steps ? { steps: line.steps } : {}) }];
  });
  return typing || queue.every((a) => shown.has(a.key)) ? drawn : [...drawn, { key: "pace-typing", mine: false, text: "", at: lines.at(-1)?.at ?? null, state: "streaming" }];
}
function doingWord(turns: readonly Sent[]): string {
  const running = turns.flatMap((t) => t.tools ?? []).at(-1)?.step;
  return running === undefined ? W.replying : Object.hasOwn(STEP_WORD, running) ? STEP_WORD[running as ToolStep] : STEP_WORD.other;
}
function settle(box: Outbox, turn: Sent) { if (box.window) { turn.told = true; if (turn.state === "failed") box.window.failed(turn.error); } box.window?.redraw(); }
const closeBubbles = (bubbles: readonly TalkBubble[]) => bubbles.map((b) => (b.open ? { ...b, open: false } : b));
function stopTurn(target: Sent, state: Sent["state"]) { target.state = state; target.bubbles = closeBubbles(target.bubbles); }
function openReply(target: Sent, force = false) { if (target.bubbles.length === 0) target.bubbles = [OPEN_BUBBLE]; if (target.state !== "stopped" && (force || target.state !== "done")) target.state = "streaming"; }

function applyStreamEvent(
  source: Source, agent: string, box: Outbox, turn: Sent, message: string, event: AgentTalkEvent,
  state: { failed: boolean; cancelled: boolean; delivery: TalkDelivery | undefined },
): void {
  switch (event.event) {
    case "talk.started":
      turn.id = event.data.message_id ?? turn.id; state.delivery = deliveryOf(event);
      if (state.delivery === "duplicate") {
        // The first attempt had arrived and nothing was posted again: the history holds this message and its reply, found by this id.
        turn.state = "done"; turn.bubbles = []; turn.replyTaken = true;
        box.window?.redraw(); box.window?.reread(); break;
      }
      if (state.delivery === "steered" && turn.id !== null) keepSteers(agent, [...keptSteers(agent), { id: turn.id, message, at: turn.at }]);
      if (state.delivery === "steered" || state.delivery === "queued") { turn.state = state.delivery === "steered" ? "done" : "queued"; turn.bubbles = []; } else openReply(turn);
      box.window?.redraw(); break;
    case "run.started":
      if (state.delivery === "queued" || state.delivery === "steered") openReply(turn, true);
      box.window?.redraw(); break;
    case "done":
      if (state.delivery === "steered" && turn.state !== "streaming" && !turn.bubbles.some((b) => b.text)) {
        const running = box.turns.find((other) => other !== turn && other.state === "streaming");
        if (running) replyFor.set(running, turn);
      }
      break;
    case "report.card": case "message.started": case "assistant.delta": case "assistant.completed": {
      keepDraftFrame(agent, event);
      const next = replyFor.get(turn), live = liveOwner.get(turn);
      if ((live || next) && event.event === "message.started") {
        if (!handedOff.has(turn)) { handedOff.add(turn); turn.bubbles = turn.bubbles.filter((b) => b.text !== ""); if (next) liveOwner.set(turn, next); }
        else if (next && live && next !== live) { if (live.state === "streaming") stopTurn(live, "done"); liveOwner.set(turn, next); }
      }
      const owner = live || next ? liveOwner.get(turn) : undefined, target = owner ?? turn;
      openReply(target, owner !== undefined);
      target.bubbles = applyAssistantFrame(target.bubbles, event); target.replyAt = Date.now() / 1000;
      if (event.event === "assistant.completed" && replySettled(target.bubbles)) {
        target.state = "done"; settle(box, target);
        keepLastLine(source, agent, plainLine(referencesAsSummaries(target.bubbles.at(-1)?.text ?? "")));
      } else box.window?.redraw();
      break;
    }
    case "tool.started": case "tool.completed": case "tool.failed": {
      const fed = liveOwner.get(turn) ?? turn;
      if (event.event === "tool.failed") { keepDraftFrame(agent, event); for (const each of new Set([turn, fed])) each.bubbles = applyAssistantFrame(each.bubbles, event); }
      if (event.event === "tool.started" && fed.state === "streaming") {
        const closed = fed.bubbles.map((b) => (b.text && b.id !== null ? { ...b, open: false } : b));
        fed.bubbles = closed.some((b) => b.open) ? closed : [...closed, OPEN_BUBBLE];
      }
      if ("step" in event.data) fed.bubbles = withStep(fed.bubbles, event);
      if ("step" in event.data) {
        const call = event.data.call_id, others = (turn.tools ?? []).filter((t) => t.call !== call);
        turn.tools = event.event === "tool.started" ? [...others, { call, step: event.data.step }] : others;
        tellRows();
      }
      box.window?.redraw(); break;
    }
    case "error": case "run.failed": case "run.cancelled":
      if (event.event === "run.cancelled") state.cancelled = true;
      else { state.failed = true; if (event.event === "error") turn.error = failedLine(event.data); }
      dropDrafts(agent, [turn, liveOwner.get(turn)]); break;
  }
}

function finalizeTurn(source: Source, agent: string, box: Outbox, turn: Sent, message: string, failed: boolean, cancelled: boolean) {
  turn.tools = [];
  const owner = liveOwner.get(turn);
  for (const fed of [turn, owner]) if (fed) fed.bubbles = fed.bubbles.filter((b) => !b.draft);
  if (turn.bubbles.length > 0 || handedOff.has(turn)) keepHistoryGoing(source, agent, false);
  if (cancelled) {
    stopTurn(turn, "stopped"); if (owner?.state === "streaming") stopTurn(owner, "done");
    turn.told = true; keepLastLine(source, agent, firstLine(message));
  } else if (handedOff.has(turn)) {
    turn.replyTaken = true; turn.bubbles = turn.bubbles.filter((b) => b.text !== "");
    if (turn.state === "streaming" || turn.state === "sending") turn.state = "done";
    if (owner && (failed || owner.state === "streaming")) {
      const done = !failed && bubblesDone(owner.bubbles);
      if (!done) owner.error = turn.error ?? owner.error;
      stopTurn(owner, done ? "done" : "failed"); settle(box, owner);
    }
  } else if (turn.state === "streaming" || turn.state === "sending") {
    if (!failed && bubblesDone(turn.bubbles)) turn.state = "done";
    else { turn.state = "failed"; keepLastLine(source, agent, firstLine(message)); }
    settle(box, turn);
  } else if (failed) box.window?.failed(turn.error);
  for (const fed of [turn, owner]) if (fed) fed.bubbles = closeBubbles(fed.bubbles);
  box.window?.redraw();
}

/** Posts a message and follows its stream. A request that gets no answer, or a stream that ends before any frame, leaves the message in the thread, not sent. */
async function deliver(source: Source, agent: string, box: Outbox, turn: Sent, request: TalkRequest): Promise<void> {
  const held = box.hasHeld ? box.heldLine : box.lastLine, message = turn.message;
  if (message) keepLastLine(source, agent, firstLine(message));
  const rowAt = box.revision;
  let result = await source.agentTalk(agent, request);
  if (!result.ok && result.code === "id_in_use") result = await source.agentTalk(agent, (turn.request = { ...request, id: newMessageId() }));
  if (!result.ok) {
    if (result.status === 0) { turn.state = "unsent"; box.window?.redraw(); box.window?.reread(); return; }
    box.turns.splice(box.turns.indexOf(turn), 1);
    if (box.revision === rowAt) keepLastLine(source, agent, held);
    const refusal = talkError(result), attached = turn.attached ?? NO_ATTACHED;
    if (box.window) box.window.refused(refusal, message, attached); else box.refusal = { line: refusal, message, attached };
    box.window?.redraw(); return;
  }
  turn.from = box.started + 1;
  if (!box.turns.some((other) => other !== turn && (other.state === "streaming" || other.state === "queued"))) openReply(turn, true);
  box.window?.reread();
  const state = { failed: false, cancelled: false, delivery: undefined as TalkDelivery | undefined };
  let heard = false;
  try { for await (const event of result.events) { heard = true; applyStreamEvent(source, agent, box, turn, message, event, state); } }
  catch (reason) { state.failed = true; console.warn("agent talk stream ended early", reason); }
  if (!heard) { Object.assign(turn, { state: "unsent", bubbles: [], from: null }); box.window?.redraw(); box.window?.reread(); return; }
  finalizeTurn(source, agent, box, turn, message, state.failed, state.cancelled);
}

export function TalkHead({ agent }: { agent: string }) {
  const { model } = useApp(), side = useSideNav(), known = model.agents.some((each) => each.id === agent);
  const parts = <>{known ? <AgentMark id={agent} /> : null}<h1 class="one-line" data-testid="screen-title"><span data-testid={known ? "agent-talk-name" : undefined}>{known ? agentName(model, agent) : W.talk}</span></h1></>;
  if (!known || side.agent !== agent) return <div class="talk-head">{parts}</div>;
  return <button type="button" class="talk-head talk-head-open" aria-label={agentName(model, agent)} onClick={() => side.open(agent, { kind: "agent" }, "chat")} data-testid="talk-head-open">{parts}</button>;
}

export function TalkPanelButton({ agent }: { agent: string }) {
  const side = useSideNav();
  if (side.agent !== agent) return null;
  const open = side.stackOf(agent).length > 0;
  return <button type="button" class="tool panel-button" aria-label={W.panel} aria-pressed={open} onClick={() => (open ? side.close(agent) : side.open(agent, { kind: "agent" }, "chat"))} data-testid="talk-panel"><PanelIcon /></button>;
}

export function AgentTalk({ agent, card }: { agent: string; card?: string }) {
  const { model, store } = useApp(), drew = useContext(SeenCtx);
  const [lines, setLines] = useState<readonly ThreadLine[] | null>(null), [flight, setFlight] = useState(NO_FLIGHT);
  const [historyError, setHistoryError] = useState(false), [loaded, setLoaded] = useState(false);
  const [text, setText] = useState(""), [attached, setAttached] = useState<Attached>(NO_ATTACHED), [afterThis, setAfterThis] = useState(false), [error, setError] = useState<string | null>(null), [, redraw] = useState(0);
  // A refused message comes back only into an empty field, judged by what the field holds when the core answers.
  const typed = useRef(text), held = useRef(attached);
  typed.current = text; held.current = attached;
  useEffect(() => { if (loaded) drew(agent); }, [loaded, agent, drew]);
  const pacing = useRef<{ agent: string; atOpen: ReadonlySet<string>; paced: Paced; queue: readonly Arrival[] } | null>(null), heldByPace = useRef(false);
  const talkChanges = store.talkWindowChanges(agent), readAt = useRef(talkChanges), readSeq = useRef(0), readApplied = useRef(0), opened = useRef(0);
  const name = agentName(model, agent) || "", box = outbox(store.source, agent), posting = box.turns.some((t) => t.state === "sending"), owns = outboxOwns(box.turns);
  const streaming = box.turns.some((t) => t.state === "streaming") || (!owns && flight.streaming), queued = box.turns.some((t) => t.state === "queued") || (!owns && flight.queued);
  const missing = store.status("items") === "ok" && !model.agents.some((each) => each.id === agent);
  const stillPacing = (turn: Sent) => sentLines(turn).some((l) => l.pace !== undefined && (l.text || l.ref) && !pacing.current?.paced.shown.has(l.pace.key));
  const showComplete = () => { if (pacing.current) pacing.current = { ...pacing.current, paced: flush(pacing.current.queue, pacing.current.paced, Date.now()) }; };

  const read = (first: boolean) => {
    const boxNow = outbox(store.source, agent), token = ++readSeq.current, number = ++boxNow.started, gen = opened.current;
    readAt.current = store.talkWindowChanges(agent);
    return store.source.agentTalkHistory(agent).then((result) => {
      if (gen !== opened.current || token < readApplied.current) return;
      if (result.kind !== "data") { if (first) { setLines((shown) => shown ?? []); if (result.kind === "failed") setHistoryError(true); } return; }
      const kept = keptLines(result.data);
      if (boxNow.turns.some((t) => unsure(kept, number, t))) return;
      readApplied.current = token; setHistoryError(false); setLoaded(true);
      const nextFlight = historyFlight(result.data), ids = new Set(kept.flatMap((l) => (l.id === undefined ? [] : [l.id])));
      const drop = (list: readonly Sent[]) => { for (const t of list) boxNow.turns.splice(boxNow.turns.indexOf(t), 1); };
      const dropped = nextFlight.streaming || nextFlight.queued ? [] : boxNow.turns.filter((t) => t.restored && t.id !== null && !ids.has(t.id));
      drop(dropped);
      // A message nobody answered that the history holds did reach the core: the history's entry is the message, with the reply it has.
      drop(boxNow.turns.filter((t) => t.state === "unsent" && t.request?.id !== undefined && ids.has(sentMessageId(agent, t.request.id))));
      keepSteers(agent, keptSteers(agent).filter((s) => !ids.has(s.id) && !dropped.some((t) => t.id === s.id)));
      const confirmed = withTurns(kept, number, boxNow.turns, stillPacing).confirmed;
      heldByPace.current = withTurns(kept, number, boxNow.turns).confirmed.length > confirmed.length;
      drop(confirmed);
      Object.assign(boxNow, { known: kept.length, last: kept.at(-1)?.id ?? null, applied: number });
      setFlight(nextFlight);
      setLines(drawsOwnDraft(boxNow.turns) ? kept : withKeptDraft(kept, result.data, agent));
      if (!boxNow.turns.length) keepLastLine(store.source, agent, lastLineOf(result.data));
    });
  };

  useEffect(() => {
    const boxNow = outbox(store.source, agent);
    const open: TalkWindow = { redraw: () => redraw((c) => c + 1), failed: (line) => setError(line ?? W.talkFailed), reread: () => read(boxNow.applied === 0), refused: (line, msg, kept) => { setError(line); if (!typed.current.trim() && !hasAttached(held.current)) { setText(msg); setAttached(kept); } } };
    boxNow.window = open; tellRows(); opened.current += 1;
    if (boxNow.refusal) { open.refused(boxNow.refusal.line, boxNow.refusal.message, boxNow.refusal.attached); boxNow.refusal = null; }
    if (boxNow.turns.some((t) => t.state === "failed" && !t.told)) {
      for (const t of boxNow.turns) if (t.state === "failed") t.told = true;
      open.failed(boxNow.turns.find((t) => t.state === "failed" && t.error)?.error);
    }
    read(true);
    return () => {
      if (boxNow.window === open) boxNow.window = null;
      if (!boxNow.window) releaseHeld(store.source, agent); else tellRows();
      opened.current += 1;
    };
  }, [agent, store]);
  useEffect(() => { if (readAt.current !== talkChanges) read(false); }, [agent, store, talkChanges]);
  const pageStreams = box.turns.some((t) => t.state === "streaming" || t.state === "sending");
  useEffect(() => {
    if (!flight.streaming || pageStreams) return;
    let live = true, timer = 0;
    const again = () => { if (live) void read(false).finally(() => { if (live) timer = window.setTimeout(again, RUNNING_READ_MS); }); };
    timer = window.setTimeout(again, RUNNING_READ_MS);
    return () => { live = false; window.clearTimeout(timer); };
  }, [agent, store, flight.streaming, pageStreams]);

  const send = () => {
    const message = text.trim(), sentAttached = attached, queue = afterThis, boxNow = outbox(store.source, agent);
    if ((!message && !hasAttached(sentAttached)) || boxNow.turns.some((t) => t.state === "sending")) return;
    showComplete(); setError(null); setText(""); setAttached(NO_ATTACHED); setAfterThis(false);
    const sentAt = Date.now() / 1000, request: TalkRequest = { parts: partsOf(message, sentAttached), after_this: queue, id: newMessageId() };
    const turn: Sent = { key: `t${++sentKeys}`, message, ...(hasAttached(sentAttached) ? { attached: sentAttached } : {}), request, bubbles: [], state: "sending", id: null, after: boxNow.last, prior: boxNow.turns.at(-1)?.id ?? null, base: boxNow.known, from: null, at: sentAt, replyAt: sentAt, told: false };
    boxNow.turns.push(turn); boxNow.window?.redraw();
    return deliver(store.source, agent, boxNow, turn, request);
  };
  const resend = (key: string) => {
    const turn = box.turns.find((t) => t.state === "unsent" && mineKey(t) === key);
    if (!turn?.request || posting) return;
    showComplete(); setError(null); turn.state = "sending"; redraw((c) => c + 1);
    void deliver(store.source, agent, box, turn, turn.request);
  };
  const stop = () => { showComplete(); redraw((c) => c + 1); void store.source.stopAgentTalk(agent); };

  const ownDraft = drawsOwnDraft(box.turns), kept = (lines ?? []).filter((l) => !(ownDraft && l.draft));
  const all = withTurns(kept, box.applied, box.turns, stillPacing).lines.filter((l) => l.asked || l.mine || l.text || l.state === "streaming" || l.ref || l.draft || l.steps?.length || l.pace?.ready === false);
  const now = Date.now(), queue = arrivalsOf(all);
  if (pacing.current?.agent !== agent) { const openedPace = flush(queue, { shown: new Set(), at: now }, now); pacing.current = { agent, atOpen: openedPace.shown, paced: openedPace, queue }; }
  const step = pace(queue, pacing.current.paced, now);
  pacing.current = { ...pacing.current, paced: step.paced, queue };
  const shown = pacedLines(all, queue, step.paced.shown, pacing.current.atOpen), newest = shown.filter((l) => l.text && !l.asked).at(-1);
  const newestLine = newest ? (newest.mine ? firstLine(newest.text) : plainLine(referencesAsSummaries(newest.text))) : "";
  useLayoutEffect(() => { if (newestLine || loaded) keepLastLine(store.source, agent, newestLine, true); }, [agent, loaded, newestLine]);
  useEffect(() => { if (step.wake === null) return; const t = window.setTimeout(() => redraw((c) => c + 1), step.wake - Date.now()); return () => window.clearTimeout(t); }, [step.wake]);
  useEffect(() => { if (step.wake === null && heldByPace.current && !queue.some((a) => a.ready && !step.paced.shown.has(a.key))) { heldByPace.current = false; void read(false); } });

  if (missing) return <section class="agent-talk" aria-label={W.talkMissing} data-testid="talk-missing"><p class="empty">{W.talkMissing}<br /><a class="text-button" href={href({ name: "talks" })} onClick={linkClick}>{W.talk}</a></p></section>;
  return (
    <section class="agent-talk" aria-label={`${name} ${W.talk}`} data-testid="agent-talk">
      <div class="agent-talk-turns">
        {lines === null && <p class="empty" data-testid="talk-loading">{W.loading}</p>}
        {shown.length ? <Thread lines={shown} agent={agent} mark={card} onResend={resend} /> : historyError ? <p class="empty" data-testid="no-turns">{W.historyFailed}</p> : null}
      </div>
      <TalkField agent={agent} className="agent-talk-form glass" text={text} onText={setText} onEnter={() => void send()} attached={attached} onAttached={setAttached} onRefuse={setError} posting={posting} streaming={streaming} open={posting || streaming || queued} afterThis={afterThis} onAfterThis={() => setAfterThis((on) => !on)} onSend={() => void send()} onStop={stop}>
        {/* Keep inside field bar: sticky phone bar covers siblings below it (lina-app#158). */}
        <DoingLine agent={agent} turn={streaming ? doingWord(box.turns) : posting ? W.sendWhyBusy : null} />
        <ErrorLine line={error ?? undefined} />
        <Glass radius={20} />
      </TalkField>
    </section>
  );
}
