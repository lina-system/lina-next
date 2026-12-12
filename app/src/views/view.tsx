// lina#25: one renderer for every view an agent makes. It knows the six kinds of part and nothing about any one kind of
// work. A write shows only after the core confirms it; a refused write keeps what the person typed and shows the latest.
import { useEffect, useState } from "preact/hooks";
import type { DeskFile } from "../data/source";
import { previewOf } from "../model/desk";
import { Contents } from "../screens/desk-file";
import { PreviewStatus } from "../screens/desk-media";
import { href, linkClick } from "../router";
import { CheckIcon } from "../ui/icons";
import type { AccessIO } from "./access-model";
import { Sharing, type Agent } from "./view-sharing";
import { SEP, VIEW_WORD, W } from "../words";
import {
  choiceShape, confirmed, SINGLE_RECORD, fieldOf, hiddenSources, itemLabel, linkField, optionOf, partState, rowsOf, shown,
  type DeskRef, type EditRefusal, type LayoutPart, type PartState, type Row, type SourceData, type ViewChange, type ViewDefinition, type ViewEdit, type ViewIO, type ViewRead,
} from "./view-model";

/** Typed but not saved, per view, part and item, so the same view opened again from a card or the Desk shows it. */
const DRAFTS = new Map<string, Readonly<Record<string, string>>>();
/** An edit whose answer was lost, kept whole: sent again it is the same request (id, source, base and change), so the
 *  core writes it once, and a source changed or made again since then answers it as a conflict instead of taking it. */
const PENDING = new Map<string, ViewEdit>();
const newRequest = () => globalThis.crypto?.randomUUID?.() ?? `r${Date.now().toString(36)}${Math.random().toString(36).slice(2)}`;

type Notice = EditRefusal;
const NOTICE_WORD: Readonly<Record<Notice, string>> = { // invalid_edit answers a value a field does not take and a file of the view that is broken alike, so it says neither.
  invalid_edit: VIEW_WORD.cannotSave, conflict: VIEW_WORD.conflict, failed: VIEW_WORD.saveFailed, not_allowed: VIEW_WORD.noAccess, unsupported: VIEW_WORD.unsupported, source_missing: VIEW_WORD.gone, unknown_view: VIEW_WORD.gone };
const STATE_WORD: Readonly<Record<"loading" | "no-access" | "missing" | "unsupported", string>> = { loading: W.loading, "no-access": VIEW_WORD.noAccess, missing: VIEW_WORD.gone, unsupported: VIEW_WORD.unsupported };

/** The core's view calls, and the Desk's file read for previews. */
/** `access` and `agents` come with an app that can let agents use a view's files (#26 v0.7). */
export interface ViewHost extends ViewIO { file(ref: DeskRef): Promise<DeskFile>; readonly access?: AccessIO; readonly agents?: readonly Agent[] }
type Filter = { readonly key: string; readonly value: string } | null;

export function ViewScreen({ id, io }: { id: string; io: ViewHost }) {
  const [view, setView] = useState<ViewRead | null>(null), [gone, setGone] = useState<string | null>(null);
  const [filters, setFilters] = useState<Readonly<Record<string, Filter>>>({});
  const [current, setCurrent] = useState<Readonly<Record<string, string>>>({});
  const [notices, setNotices] = useState<Readonly<Record<string, Notice | null>>>({});
  const [busy, setBusy] = useState<ReadonlySet<string>>(new Set());
  const [, redraw] = useState(0);
  useEffect(() => {
    let live = true;
    void io.open(id).then((r) => { if (!live) return; if (r.ok) setView(r.view); else setGone(r.code === "not_allowed" ? VIEW_WORD.noAccess : VIEW_WORD.gone); }, () => live && setGone(VIEW_WORD.gone));
    return () => { live = false; };
  }, [id, io]);
  if (gone) return <p class="empty" data-testid="view-gone">{gone}</p>;
  if (!view) return <p class="empty">{W.loading}</p>;
  const def = view.definition, hidden = hiddenSources(def);
  const setData = (name: string, data: SourceData) => setView((v) => (v ? { ...v, sources: { ...v.sources, [name]: data } } : v));
  const draft = (slot: string) => DRAFTS.get(`${id}/${slot}`);
  const setDraft = (slot: string, values: Readonly<Record<string, string>> | null) => { if (values) DRAFTS.set(`${id}/${slot}`, values); else DRAFTS.delete(`${id}/${slot}`); redraw((n) => n + 1); };

  /** The view as the core has it now: its sources and what this caller may still do with them. */
  async function reread(source: string): Promise<SourceData | null> {
    const r = await io.open(id).catch(() => null);
    if (!r?.ok) { if (r) setGone(r.code === "not_allowed" ? VIEW_WORD.noAccess : VIEW_WORD.gone); return null; }
    setView(r.view);
    return r.view.sources[source] ?? null;
  }

  async function edit(part: LayoutPart, slot: string, source: string, change: ViewChange, base: SourceData | undefined): Promise<SourceData | null> {
    const pending = `${id}/${slot}`, lost = PENDING.get(pending);
    const again = lost !== undefined && lost.source === source && JSON.stringify(lost.change) === JSON.stringify(change);
    const request: ViewEdit = again ? lost : { id, source, base: base?.state === "ok" ? base.version ?? "" : "", request_id: newRequest(), change };
    PENDING.set(pending, request);
    setBusy((b) => new Set(b).add(slot));
    const r = await io.edit(request).catch(() => ({ ok: false as const, code: "failed" as const }));
    setBusy((b) => { const n = new Set(b); n.delete(slot); return n; });
    if (r.ok) {
      PENDING.delete(pending);
      setNotices((n) => ({ ...n, [part.id]: null }));
      // A request sent again is answered with the source as it is now, which may hold others' writes since: read it.
      if (again) return (await reread(source)) ?? { state: "ok", version: r.version, records: [] };
      const next = confirmed(base, change, r); setData(source, next); return next;
    }
    if (r.code !== "failed") PENDING.delete(pending);
    if (r.code === "conflict" && r.current) setData(source, { state: "ok", version: r.current.version, records: [...r.current.records] });
    if (r.code === "source_missing") setData(source, { state: "missing" });
    // Access taken back, a source gone: what the screen may still do comes from the core again, the typed values stay.
    if (r.code === "not_allowed" || r.code === "source_missing" || r.code === "unknown_view") void reread(source);
    setNotices((n) => ({ ...n, [part.id]: r.code }));
    return null;
  }

  const ctx: Ctx = { io, view, def, hidden, filters, current, busy, draft, setDraft, edit, setFilters, setCurrent };
  return (
    <article class="detail view" data-testid="view">
      <h2 class="view-title">{def.title}</h2>
      <Originals ctx={{ def, hidden, view }} />
      {io.access && io.agents ? <Sharing def={def} view={view} hidden={hidden} io={io.access} agents={io.agents} /> : null}
      {def.layout.map((part) => {
        const state = partState(part, view), notice = notices[part.id];
        return (
          <section key={part.id} class={`view-part is-${state}`} data-testid="view-part" data-part={part.id} data-state={state}>
            {state === "ready" || state === "empty" || state === "read-only" ? <Part part={part} state={state} ctx={ctx} /> : <p class="view-state">{STATE_WORD[state]}</p>}
            {notice ? <p class="write-error" role="alert" data-testid="view-notice">{NOTICE_WORD[notice]}</p> : null}
          </section>
        );
      })}
    </article>
  );
}

type Ctx = {
  io: ViewHost; view: ViewRead; def: ViewDefinition; hidden: ReadonlySet<string>;
  filters: Readonly<Record<string, Filter>>; current: Readonly<Record<string, string>>; busy: ReadonlySet<string>;
  draft: (slot: string) => Readonly<Record<string, string>> | undefined; setDraft: (slot: string, values: Readonly<Record<string, string>> | null) => void;
  edit: (part: LayoutPart, slot: string, source: string, change: ViewChange, base: SourceData | undefined) => Promise<SourceData | null>;
  setFilters: (f: (was: Readonly<Record<string, Filter>>) => Readonly<Record<string, Filter>>) => void;
  setCurrent: (f: (was: Readonly<Record<string, string>>) => Readonly<Record<string, string>>) => void;
};

function Part({ part, state, ctx }: { part: LayoutPart; state: PartState; ctx: Ctx }) {
  const readOnly = state === "read-only";
  switch (part.kind) {
    case "collection": return <Collection part={part} ctx={ctx} />;
    case "input": return <Fields part={part} source={part.source ?? ""} slot={part.id} readOnly={readOnly} ctx={ctx} />;
    case "choice": return <Choice part={part} readOnly={readOnly} ctx={ctx} />;
    case "preview": return <Preview part={part} ctx={ctx} />;
    case "memo": return <Memo part={part} readOnly={readOnly} ctx={ctx} />;
    case "status": return <Status part={part} ctx={ctx} />;
    default: return null;
  }
}

const label = (ctx: Ctx, source: string, row: Row) => itemLabel(ctx.def, ctx.hidden, source, row.id, ctx.view.sources[source]);

function Collection({ part, ctx }: { part: LayoutPart; ctx: Ctx }) {
  const source = part.source ?? "", rows = rowsOf(ctx.view.sources[source]), cols = (part.fields ?? []).filter((f) => !part.hide?.includes(f.key)), filter = ctx.filters[part.id];
  const visible = filter ? rows.filter((r) => r.values[filter.key] === filter.value) : rows;
  if (!visible.length) return <p class="empty">{W.empty}</p>;
  if (rows[0]?.file) return <ul class="rows view-rows">{visible.map((r) => <li key={r.id} class="row"><span class="title">{label(ctx, source, r)}</span></li>)}</ul>;
  const cell = (r: Row, key: string) => { const f = fieldOf(ctx.def, source, key); return f?.type === "bool" ? (r.values[key] === true ? <CheckIcon /> : null) : shown(ctx.def, ctx.hidden, f, r.values[key], ctx.view.sources); };
  return (
    <div class="md-table view-table"><table>
      <thead><tr>{cols.map((c) => <th key={c.key}>{c.label}</th>)}</tr></thead>
      <tbody>{visible.map((r) => <tr key={r.id}>{cols.map((c) => <td key={c.key}>{cell(r, c.key)}</td>)}</tr>)}</tbody>
    </table></div>
  );
}

function Status({ part, ctx }: { part: LayoutPart; ctx: Ctx }) {
  const source = part.source ?? "", key = part.key ?? "", field = fieldOf(ctx.def, source, key), rows = rowsOf(ctx.view.sources[source]), target = part.of ?? "";
  const values = field?.options?.map(optionOf) ?? [...new Set(rows.map((r) => r.values[key]).filter((v): v is string => typeof v === "string"))].map((v) => ({ value: v, label: v }));
  const count = (v: string) => rows.filter((r) => r.values[key] === v).length;
  if (!part.filter) return <p class="sub view-status">{values.map((o) => `${o.label} ${count(o.value)}`).join(SEP)}</p>;
  const now = ctx.filters[target]?.value ?? null;
  return (
    <div class="view-chips" role="group">
      {[{ value: null, label: VIEW_WORD.all }, ...values].map((o) => (
        <button key={o.value ?? ""} type="button" class="view-chip" aria-pressed={now === o.value} onClick={() => ctx.setFilters((f) => ({ ...f, [target]: o.value === null ? null : { key, value: o.value } }))}>
          {o.label}{o.value === null ? null : <span class="count"> {count(o.value)}</span>}
        </button>
      ))}
    </div>
  );
}

function Choice({ part, readOnly, ctx }: { part: LayoutPart; readOnly: boolean; ctx: Ctx }) {
  // The whole choice is one value of the one record of a single source: one set moves it, and the saved choice stays
  // until the core confirms the next one. A refused or lost attempt stays marked and is sent again on a tap.
  const of = part.of ?? "", into = part.source ?? "", key = part.key ?? "", one = choiceShape(ctx.def, part) === "one", items = rowsOf(ctx.view.sources[of]);
  const stored = rowsOf(ctx.view.sources[into]).find((r) => r.id === SINGLE_RECORD)?.values[key];
  const saved: readonly string[] = one ? (typeof stored === "string" ? [stored] : []) : Array.isArray(stored) ? stored.map(String) : [];
  const held = ctx.draft(part.id)?.chosen, attempt: readonly string[] | null = held === undefined ? null : held ? held.split("\n") : [];
  const send = async (next: readonly string[]) => {
    ctx.setDraft(part.id, { chosen: next.join("\n") });
    const value = one ? next[0] ?? null : next;
    if (await ctx.edit(part, part.id, into, { set: { record: SINGLE_RECORD, values: { [key]: value } } }, ctx.view.sources[into])) ctx.setDraft(part.id, null);
  };
  const tap = (item: string) => {
    ctx.setCurrent((c) => ({ ...c, [of]: item }));
    // Of several picks, a tap on a marked item sends the held attempt again as it was; a tap on another changes it.
    const marked = attempt !== null && attempt.includes(item) !== saved.includes(item), from = attempt ?? saved;
    const next = one ? [item] : marked ? from : from.includes(item) ? from.filter((x) => x !== item) : [...from, item];
    if (attempt === null && next.length === saved.length && next.every((x) => saved.includes(x))) return;
    void send(next);
  };
  return (
    <div class="view-chips" role="group">
      {items.map((it) => {
        const on = saved.includes(it.id), waiting = attempt !== null && attempt.includes(it.id) !== on;
        return (
          <button key={it.id} type="button" class={`view-chip${waiting ? " is-pending" : ""}`} aria-pressed={on} data-pending={waiting || undefined} aria-busy={ctx.busy.has(part.id) || undefined}
            disabled={readOnly || it.file?.version === null || ctx.busy.has(part.id)} onClick={() => tap(it.id)}>{on ? <CheckIcon /> : null}{label(ctx, of, it)}</button>
        );
      })}
    </div>
  );
}

function Fields({ part, source, slot, readOnly, ctx, extra }: { part: LayoutPart; source: string; slot: string; readOnly: boolean; ctx: Ctx; extra?: Readonly<Record<string, unknown>> }) {
  const values = ctx.draft(slot) ?? {}, fields = part.fields ?? [];
  const submit = async (e: Event) => {
    e.preventDefault();
    const typed: Record<string, unknown> = {};
    for (const { key } of fields) { const f = fieldOf(ctx.def, source, key), v = values[key]; if (v === undefined || v === "") continue; typed[key] = f?.type === "number" ? Number(v) : f?.type === "bool" ? v === "true" : v; }
    // What was typed while the save was on its way was not sent: only the values sent are cleared once saved.
    const sent = ctx.draft(slot);
    if (await ctx.edit(part, slot, source, { add: { values: { ...extra, ...typed } } }, ctx.view.sources[source]) && ctx.draft(slot) === sent) ctx.setDraft(slot, null);
  };
  return (
    <form class="view-input" onSubmit={(e) => void submit(e)}>
      {fields.map(({ key, label: name }) => {
        const f = fieldOf(ctx.def, source, key), set = (v: string) => ctx.setDraft(slot, { ...values, [key]: v }), value = values[key] ?? "";
        return (
          <label key={key} class="view-field"><span>{name}</span>
            {f?.type === "choice" ? <select name={key} value={value} disabled={readOnly} onChange={(e) => set(e.currentTarget.value)}><option value="" />{f.options?.map(optionOf).map((o) => <option key={o.value} value={o.value}>{o.label}</option>)}</select>
              : f?.type === "bool" ? <input type="checkbox" name={key} checked={value === "true"} disabled={readOnly} onChange={(e) => set(String(e.currentTarget.checked))} />
              : f?.type === "number" ? <input type="number" name={key} value={value} disabled={readOnly} onInput={(e) => set(e.currentTarget.value)} />
              : f?.type === "date" ? <input type="date" name={key} value={value} disabled={readOnly} onInput={(e) => set(e.currentTarget.value)} />
              : <input type="text" name={key} value={value} disabled={readOnly} onInput={(e) => set(e.currentTarget.value)} />}
          </label>
        );
      })}
      {readOnly ? null : <button type="submit" class="view-button" disabled={ctx.busy.has(slot) || !Object.values(values).some((v) => v.trim())} aria-busy={ctx.busy.has(slot) || undefined}>{VIEW_WORD.add}</button>}
    </form>
  );
}

function Memo({ part, readOnly, ctx }: { part: LayoutPart; readOnly: boolean; ctx: Ctx }) {
  const of = part.of ?? "", into = part.source ?? "", link = linkField(ctx.def, into, of), items = rowsOf(ctx.view.sources[of]);
  const item = ctx.current[of] ?? (items.length === 1 ? items[0].id : null), row = items.find((i) => i.id === item);
  if (!link) return <p class="view-state">{VIEW_WORD.unsupported}</p>;
  if (!row) return null;
  return (
    <div class="view-memo">
      <p class="view-subject" data-testid="view-subject">{label(ctx, of, row)}</p>
      <Fields part={part} source={into} slot={`${part.id}/${row.id}`} readOnly={readOnly} ctx={ctx} extra={{ [link]: row.id }} />
    </div>
  );
}

function Preview({ part, ctx }: { part: LayoutPart; ctx: Ctx }) {
  const of = part.of ?? "", items = rowsOf(ctx.view.sources[of]), now = ctx.current[of] ?? null, row = items.find((i) => i.id === now);
  return (
    <div class="view-preview">
      <div class="view-tabs" role="tablist">{items.map((it) => <button key={it.id} type="button" role="tab" class="view-tab" aria-selected={it.id === now} disabled={it.file?.version === null} onClick={() => ctx.setCurrent((c) => ({ ...c, [of]: it.id }))}>{label(ctx, of, it)}</button>)}</div>
      {row?.file ? <FileShown key={row.id} file={row.file} name={label(ctx, of, row)} io={ctx.io} /> : null}
    </div>
  );
}

function FileShown({ file, name, io }: { file: DeskRef; name: string; io: ViewHost }) {
  const [got, setGot] = useState<DeskFile | null>(null), kind = previewOf(file.path.slice(file.path.lastIndexOf("/") + 1));
  useEffect(() => { let live = true; void io.file(file).then((f) => live && setGot(f), () => live && setGot({ ok: false, status: 0 })); return () => { live = false; }; }, [file.repo, file.path]);
  const content = got?.ok ? (got.kind === "bytes" ? got.blob : got.url) : null;
  return <>{!got || !got.ok ? <PreviewStatus state={!got ? "loading" : "failed"} /> : null}{kind && content !== null ? <Contents preview={kind} name={name} content={content} /> : null}</>;
}

/** The Desk files a view reads, to open as they are. Files whose names the view hides are left out, or this would name them. */
function Originals({ ctx }: { ctx: Pick<Ctx, "def" | "hidden" | "view"> }) {
  const files = Object.entries(ctx.def.sources).flatMap(([name, s]) => (s.kind === "files" && !ctx.hidden.has(name) ? rowsOf(ctx.view.sources[name]).filter((r) => r.file && r.file.version !== null) : []));
  if (!files.length) return null;
  return (
    <details class="view-originals" data-testid="view-originals">
      <summary>{VIEW_WORD.originals}</summary>
      <ul class="rows">{files.map((r) => <li key={r.id} class="row"><a href={href({ name: "file", repo: r.file!.repo, path: r.file!.path })} onClick={linkClick}>{r.file!.path.slice(r.file!.path.lastIndexOf("/") + 1)}</a></li>)}</ul>
    </details>
  );
}
