import type { ComponentChildren } from "preact";
import { useLayoutEffect, useRef, useState } from "preact/hooks";
import type { Answer, GoalItem, Item } from "../api/client";
import { KoreanInput } from "../korean-input";
import { WORK_ONLY } from "../mode";
import { chatHolding, goalCards, itemChoices, itemContext, itemLine, itemWords, ownTitle, storedTitle, type Model } from "../model";
import { nowMayShow } from "../model/fold";
import { endable, stopResult } from "../model/items";
import { plainText } from "../model/plain";
import { answerOf } from "../model/timeline";
import { answerLabel, goalAsk } from "../model/todos";
import { CardReports } from "../report/viewer";
import { back, baseOf, href, isFrame, navigate, openTodoPanel, parse } from "../router";
import { ago, dayLabel } from "../time";
import { useActions } from "../ui/actions";
import { CardMark, useCards } from "../ui/card";
import { GoalViews } from "../views/view-route";
import { agentName, Box, CardRowView, ErrorLine, itemTime, Link, useApp, useDismiss } from "../ui/parts";
import { CRUMB, DETAIL_WORD, SEP, W } from "../words";
import { SendButton } from "./comments";
import { StoryBoxes } from "./item-detail";

export const Header = ({ title, line, children }: { title: ComponentChildren; line?: string | null; children?: ComponentChildren }) =>
  <header class="detail-head"><FrameClose /><h1 class="detail-title">{title}</h1>{line ? <p class="head-line" data-testid="head-line">{line}</p> : null}{children}</header>;

function closeFrame() {
  const hash = window.location.hash || "#/", stack = (window.history.state as { stack?: readonly string[] } | null)?.stack ?? [hash];
  let frames = 0;
  while (frames < stack.length && isFrame(parse(stack[stack.length - 1 - frames]))) frames += 1;
  const scroll = document.querySelector<HTMLElement>(".list-pane")?.scrollTop ?? null;
  const focusRow = () => {
    if (isFrame(parse(window.location.hash || "#/"))) return;
    const pane = document.querySelector<HTMLElement>(".list-pane");
    if (pane && scroll !== null) pane.scrollTop = scroll;
    [...document.querySelectorAll<HTMLAnchorElement>(".list-pane a")].find((l) => l.getAttribute("href") === hash)?.focus({ preventScroll: true });
  };
  if (frames < stack.length) {
    window.addEventListener("popstate", () => setTimeout(focusRow), { once: true });
    if (frames === 1) back(); else window.history.go(-frames);
  } else { navigate(baseOf(parse(hash), stack), { replace: true }); setTimeout(focusRow); }
}

function FrameClose() {
  const { wide } = useApp(), shown = wide && isFrame(parse(window.location.hash || "#/"));
  useDismiss(shown, closeFrame, { skip: () => Boolean(document.querySelector(".popover")) });
  return shown ? <button type="button" class="text-button frame-close" onClick={closeFrame} data-testid="frame-close">{W.close}</button> : null;
}

const itemHead = (model: Model, item: Item) => itemContext(model.items, item) || item.title;

function AnswerPlace({ answerKey, target, label, choices = [], labelOf = (c) => c, recommended = null, draft = null, onSend, testid }: { answerKey: string; target: { kind: "item" | "card"; id: string }; label: string; choices?: readonly string[]; labelOf?: (c: string) => string; recommended?: string | null; draft?: string | null; onSend?: (a: string) => void; testid: string }) {
  const actions = useActions(), error = actions.error(answerKey), busy = actions.busy(answerKey), [text, setText] = useState(error?.text ?? draft ?? "");
  const send = (answer: string) => {
    const body = answer.trim();
    if (!body || busy) return;
    onSend?.(body);
    actions.answer(answerKey, target, choices.includes(body) ? { option: body } : { text: body } satisfies Answer);
  };
  return (
    <div class="answer-place" data-testid={testid}>
      {choices.length ? (
        <div class="choices" role="group" aria-label={label}>
          {[...choices].sort((a, b) => Number(b === recommended) - Number(a === recommended)).map((c) => <button key={c} type="button" class={`choice${c === recommended ? " is-filled" : ""}`} disabled={busy} onClick={() => send(c)}>{labelOf(c)}</button>)}
          {busy ? <span class="send-why" data-testid="send-why">{W.sendWhyBusy}</span> : null}
        </div>
      ) : <form class="comment-form" onSubmit={(e) => { e.preventDefault(); send(text); }}><KoreanInput label={label} value={text} onValue={setText} inline /><SendButton busy={busy} empty={!text.trim()} /></form>}
      <ErrorLine line={error?.line} />
    </div>
  );
}

function AnsweredDecision({ item, sent = null }: { item: Item; sent?: string | null }) {
  const { model, now } = useApp(), answer = sent === null ? answerOf(item) : { text: sent, at: null };
  if (item.kind !== "todo") return null;
  return <Box title={[W.ask, W.answer].join(SEP)} testid="decision-answered">{answer ? <p class="box-text">{plainText(answer.text)}</p> : null}<span class="sub">{[agentName(model, item.agent), W.answered, answer?.at ? ago(now - answer.at) : null].filter(Boolean).join(SEP)}</span></Box>;
}

function ItemDecision({ item }: { item: Item }) {
  const { model } = useApp(), actions = useActions(), key = `decide:${item.id}`, [sent, setSent] = useState<string | null>(null);
  if (item.kind !== "todo" || (item.todo.answered_by !== null && itemChoices(item).length === 0 && !answerOf(item)?.text)) return null;
  if (item.todo.answered_by !== null) return <AnsweredDecision item={item} />;
  const labelOf = (c: string) => answerLabel(item, c);
  if (actions.pending().hidden.has(key)) return <AnsweredDecision item={item} sent={sent === null ? null : labelOf(sent)} />;
  return (
    <>
      <Box testid="decision"><span class="sub">{agentName(model, item.agent)}</span></Box>
      <AnswerPlace key={key} answerKey={key} target={{ kind: "item", id: item.id }} label={W.answerField} choices={itemChoices(item)} labelOf={labelOf} recommended={item.todo.recommend || null} draft={sent} onSend={setSent} testid="decision-answer" />
    </>
  );
}

function DoneHead({ item }: { item: Item }) {
  const { model, now } = useApp(), cardFor = useCards(), actions = useActions(), line = itemLine(model, item);
  const stopped = item.kind === "task" && line.state === "stopped" && !line.reason, result = stopped ? stopResult(item) : null;
  const whyLine = item.kind === "todo" && goalAsk(item) ? null : item.line || null;
  const current = item.kind === "task" && (line.state === "in_progress" || line.state === "waiting" || line.state === "stopped") && whyLine && whyLine !== result && nowMayShow(whyLine, true) ? whyLine : null;
  const answered = item.kind === "todo" && (item.todo.answered_by !== null || actions.pending().hidden.has(`decide:${item.id}`)) && item.state !== "done";
  const answer = answered && item.todo.answered_by !== null ? answerOf(item) : null;
  const plain = item.kind === "todo" && endable(item), card = plain ? cardFor(item) : null, time = itemTime(line, now);
  return (
    <>
      <div class="head-check">
        {card?.mark.kind === "checkbox" ? <CardMark card={card} /> : null}
        {answered ? <span class="sub"><span class="state" data-testid="state">{W.answered}</span>{answer ? <span class="time">{`${SEP}${ago(now - answer.at)}`}</span> : null}</span>
          : !(plain && line.reason === "decision") ? <span class="sub"><span class="state" data-state={line.state} data-testid="state">{line.reason === "ceiling" ? <Link href={href({ name: "todos" })}>{itemWords(line)}</Link> : itemWords(line)}</span>{time ? <span class="time">{`${SEP}${time}`}</span> : null}</span> : null}
      </div>
      {card?.mark.kind === "checkbox" ? <ErrorLine line={actions.cardError(item.id)} /> : null}
      {result ? <WholeReason text={result} /> : null}
      {current ? <span class="sub" data-testid="task-line">{current}</span> : null}
      {item.kind === "goal" && whyLine ? <span class="sub" data-testid="goal-line">{whyLine}</span> : null}
      {item.due ? <span class="sub item-due" data-testid="item-due">{`${W.due}${SEP}`}<span class={`due-date${item.due < model.today ? " is-overdue" : item.due === model.today ? " is-today" : ""}`}>{dayLabel(item.due)}</span></span> : null}
      {WORK_ONLY && item.agent && model.agents.some((e) => e.id === item.agent) ? <span class="sub" data-testid="assigned-bot">{W.assignedBot(agentName(model, item.agent))}</span> : null}
    </>
  );
}

const titleKey = (id: string) => `title:${id}`;

function GoalTitle({ item, shown }: { item: Item; shown: string }) {
  const actions = useActions(), key = titleKey(item.id), field = useRef<{ from: string; text: string } | null>(null);
  const [text, setText] = useState<string | null>(null), [holdFocus, setHoldFocus] = useState(true);
  const open = () => { const from = storedTitle(item.title) ?? item.title; actions.dismiss(key); field.current = { from, text: from }; setHoldFocus(true); setText(from); };
  const close = () => { field.current = null; actions.dismiss(key); setText(null); };
  const send = async (fromEnter: boolean) => {
    if (!field.current || actions.busy(key) || !field.current.text.trim()) return;
    setHoldFocus(fromEnter);
    if (await actions.rename(item.id, field.current.text)) close();
  };
  const leave = () => { if (!field.current || actions.busy(key)) return; if (field.current.text === field.current.from) close(); else void send(false); };
  if (text === null) return <button type="button" class="detail-title-edit" aria-label={W.renameGoal(shown)} onClick={open}>{shown}</button>;
  return <KoreanInput label={W.goalTitle} value={text} onValue={(next) => { if (field.current) field.current.text = next; setText(next); }} onEnter={() => void send(true)} onEscape={close} onBlur={leave} autoFocus={holdFocus} disabled={actions.busy(key)} inline />;
}

function TodoKeeper({ item }: { item: Item }) {
  const { model } = useApp(), owner = item.doer ?? item.agent, keeper = chatHolding(model, item.id) ?? (model.agents.some((a) => a.id === owner) ? owner : null);
  if (!keeper) return null;
  const name = agentName(model, keeper), route = parse(window.location.hash || "#/");
  const go = () => (route.name === "todos" ? openTodoPanel({ kind: "chat", agent: keeper, card: item.id }) : navigate({ name: "talk", id: keeper, card: item.id }));
  return <><span class="sub" data-testid="item-keeper">{W.kept(name)}</span>{!(route.name === "talk" && route.id === keeper) && <div><button type="button" class="text-button" onClick={go} data-testid="item-chat">{W.talkTo(name)}</button></div>}</>;
}

function GoalBody({ item }: { item: GoalItem }) {
  const { model } = useApp(), actions = useActions(), { rows } = goalCards(model, item);
  return (
    <article class="detail" data-testid="screen-goal">
      <Header title={<GoalTitle key={item.id} item={item} shown={itemHead(model, item)} />}><ErrorLine line={actions.error(titleKey(item.id))?.line} /><DoneHead item={item} />{WORK_ONLY ? null : <TodoKeeper item={item} />}</Header>
      <StoryBoxes id={item.id} />
      {WORK_ONLY ? null : <GoalViews goal={item.id} />}
      {!WORK_ONLY && rows.length ? <Box title={W.cards}><ul class="rows" aria-label={W.cards}>{rows.map((card) => <CardRowView key={card.key} card={card} />)}</ul></Box> : null}
    </article>
  );
}

function TodoBody({ item }: { item: Item }) {
  const { model } = useApp(), parent = !WORK_ONLY && item.goal_id ? model.items.get(item.goal_id) : null, parentTitle = parent?.kind === "goal" ? storedTitle(parent.title) : null;
  const ownName = ownTitle(item);
  const title = parent && parentTitle ? <><Link href={href({ name: "goal", id: parent.id })}>{parentTitle}</Link>{ownName && `${CRUMB}${ownName}`}</> : itemHead(model, item);
  return (
    <article class="detail" data-testid="screen-item">
      <Header title={title}><DoneHead item={item} />{WORK_ONLY ? null : <TodoKeeper item={item} />}{parent?.kind === "goal" && !parentTitle && <Link href={href({ name: "goal", id: parent.id })}>{W.agentGoals}</Link>}</Header>
      <StoryBoxes id={item.id} />{WORK_ONLY ? <ItemDecision key={item.id} item={item} /> : <CardReports id={item.id} />}
    </article>
  );
}

function WholeReason({ text }: { text: string }) {
  const [open, setOpen] = useState(false), [cut, setCut] = useState(false), reason = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    const measure = () => setCut(Boolean(reason.current && reason.current.scrollHeight > reason.current.clientHeight + 1));
    if (!open) measure();
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, [text, open]);
  return <><span ref={reason} class={open ? "sub wrap-line stop-reason" : "sub wrap-line stop-reason is-clamped"} data-testid="stop-reason">{text}</span>{cut || open ? <button type="button" class="fold-toggle" aria-expanded={open} onClick={() => setOpen(!open)}>{open ? DETAIL_WORD.close : DETAIL_WORD.more}</button> : null}</>;
}

export function ItemScreen({ id }: { id: string }) {
  const { store } = useApp(), item = store.item(id), status = store.status("item", id);
  if (!item) return status === "missing" ? <p class="empty">{W.notFound}</p> : <p class="empty" data-testid="detail-loading">{W.loading}</p>;
  return item.kind === "goal" ? <GoalBody item={item} /> : <TodoBody item={item} />;
}

export const GoalScreen = ItemScreen;
