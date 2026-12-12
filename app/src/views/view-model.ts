// lina#25 / lina#26: a view an agent makes for a piece of work. A view is data: named sources (a records file it keeps,
// or existing Desk files it only reads) and a layout of parts over them. The core opens it by an id that survives moves,
// answers what the person may do with each source (`can`, from Permissions), and takes every write as one edit over the
// version the screen showed. Shapes follow the #26 contract v0.1; nothing here decides access or where a source lives.

import type { DeskViewEditBody, DeskViewRead, DeskViewsList, ViewChangeBody, ViewDefinitionDoc, ViewRecordBody, ViewShownSource } from "../api/client";

export const PART_KINDS = ["collection", "input", "choice", "preview", "memo", "status"] as const;
/** The shapes come from #26's schemas. The screen reads parts and sources through the loose shapes below, which every
 *  schema'd part and source fits (checked by `partsOf` and `sourceOf`), so a part of a newer definition still reads. */
export type ViewDefinition = ViewDefinitionDoc;
export type FieldType = "text" | "number" | "date" | "bool" | "choice" | "item" | "items";
export type FieldOption = { readonly value: string; readonly label: string };
export interface FieldDef { readonly type: FieldType; readonly options?: readonly FieldOption[]; readonly of?: string }
export interface DeskRef { readonly repo: string; readonly path: string }
export interface FileRef extends DeskRef { readonly id: string }
export type SourceDef =
  | { readonly kind: "records"; readonly single?: boolean; readonly file: DeskRef; readonly fields: Readonly<Record<string, FieldDef>> }
  | { readonly kind: "files"; readonly files: readonly FileRef[] };
export type Action = "add" | "set" | "remove";
export interface LayoutField { readonly key: string; readonly label: string }
export interface LayoutPart {
  readonly id: string; readonly kind: string; readonly of?: string; readonly source?: string; readonly fields?: readonly LayoutField[];
  readonly hide?: readonly string[]; readonly one?: boolean; readonly key?: string; readonly filter?: boolean; readonly labels?: "shown" | "hidden";
}
export const partsOf = (def: ViewDefinition): readonly LayoutPart[] => def.layout;
export const sourceOf = (def: ViewDefinition, name: string): SourceDef | undefined => def.sources[name];
/** The files a view's sources name, each under its source: what the owner may allow an agent, one by one. The
 *  definition is not among them: only the view's own agent reads it. */
export interface SourceFile { readonly source: string; readonly item: string | null; readonly file: DeskRef }
export const sourceFiles = (def: ViewDefinition): readonly SourceFile[] => Object.entries(def.sources).flatMap(([source, s]: [string, SourceDef]): SourceFile[] =>
  s.kind === "records" ? [{ source, item: null, file: { repo: s.file.repo, path: s.file.path } }] : s.files.map((f) => ({ source, item: f.id, file: { repo: f.repo, path: f.path } })));

export type ViewRecord = ViewRecordBody & { readonly [field: string]: unknown };
/** A file of a files source as read now; `version` null is a file that is gone or that the caller may not read. */
export type ViewFile = NonNullable<ViewShownSource["files"]>[number];
export type SourceData = ViewShownSource;
export type ViewRead = DeskViewRead;
export type ViewChange = ViewChangeBody;
export type ViewEdit = DeskViewEditBody;
export type EditRefusal = "conflict" | "source_missing" | "not_allowed" | "unsupported" | "invalid_edit" | "unknown_view" | "failed";
export type ViewEditResult =
  | { readonly ok: true; readonly version: string; readonly record: ViewRecord | null }
  | { readonly ok: false; readonly code: EditRefusal; readonly source?: string; readonly current?: { readonly version: string; readonly records: readonly ViewRecord[] } };
export type ViewOpen = { readonly ok: true; readonly view: ViewRead } | { readonly ok: false; readonly code: "unknown_view" | "not_allowed" | "failed" };
export type ViewSummary = DeskViewsList["views"][number];
export type ViewList = { readonly ok: true; readonly views: readonly ViewSummary[] } | { readonly ok: false; readonly status: number };
export interface ViewIO { open(id: string): Promise<ViewOpen>; edit(edit: ViewEdit): Promise<ViewEditResult> }

export type PartState = "loading" | "ready" | "empty" | "read-only" | "no-access" | "missing" | "unsupported";
const KNOWN: ReadonlySet<string> = new Set(PART_KINDS);

/** The one record of a `single` source, which the core writes when it makes the source. */
export const SINGLE_RECORD = "one";

/**
 * How a choice is stored: in the one record of a `single` source, as an `item` field (one pick) or an `items` field
 * (several). Moving a pick, or changing the set, is then one value in one write, so a refused, lost or resent write
 * keeps or repeats the whole choice. Any other shape is not drawn.
 */
export function choiceShape(def: ViewDefinition, part: LayoutPart): "one" | "many" | null {
  const source = sourceOf(def, part.source ?? ""), field = fieldOf(def, part.source ?? "", part.key ?? "");
  if (source?.kind !== "records" || !source.single || field?.of !== part.of) return null;
  return part.one ? (field?.type === "item" ? "one" : null) : field?.type === "items" ? "many" : null;
}

/** Sources a part reads. A status part's `of` names the collection it filters, not a source. */
export const readsOf = (part: LayoutPart): readonly string[] =>
  [part.kind === "choice" || part.kind === "preview" || part.kind === "memo" ? part.of : undefined, part.kind === "preview" ? undefined : part.source].filter((s): s is string => s !== undefined);
/** The records source a part writes, and the actions it needs there. */
const WRITES: Readonly<Partial<Record<string, readonly Action[]>>> = { input: ["add"], memo: ["add"], choice: ["set"] };

/** A part's state comes from the definition's kinds and the core's answer only: never from where a source lives. */
export function partState(part: LayoutPart, view: ViewRead | null): PartState {
  if (!KNOWN.has(part.kind)) return "unsupported";
  if (part.kind === "choice" && view && !choiceShape(view.definition, part)) return "unsupported";
  if (!view) return "loading";
  for (const name of readsOf(part)) {
    const data = view.sources[name];
    if (!data || data.state === "denied" || !view.can.sources[name]?.includes("read")) return "no-access";
    if (data.state === "missing") return "missing";
  }
  const needs = WRITES[part.kind], write = part.source;
  if (needs && write) {
    const allowed = view.can.sources[write] ?? [], offered = view.definition.actions?.[write] ?? [];
    if (!needs.every((a) => allowed.includes(a) && offered.includes(a))) return "read-only";
  }
  if (part.kind === "collection" && rowsOf(view.sources[part.source ?? ""]).length === 0) return "empty";
  return "ready";
}

export type Row = { readonly id: string; readonly values: Readonly<Record<string, unknown>>; readonly file?: ViewFile };
export function rowsOf(data: SourceData | undefined): readonly Row[] {
  if (!data || data.state !== "ok") return [];
  return data.files?.map((f) => ({ id: f.id, values: {}, file: f })) ?? data.records?.map((r) => ({ id: r.id, values: r as ViewRecord })) ?? [];
}
/** A file the caller can use now: there, and readable. */
export const usable = (row: Row) => !row.file || row.file.version !== null;

export const optionOf = (o: FieldOption) => o;
export const fieldOf = (def: ViewDefinition, source: string, key: string): FieldDef | undefined => { const s = sourceOf(def, source); return s?.kind === "records" ? s.fields[key] : undefined; };

/** Files sources whose names the view hides anywhere: hidden everywhere they show, or a table would give them away. */
export const hiddenSources = (def: ViewDefinition): ReadonlySet<string> =>
  new Set(partsOf(def).filter((p) => p.labels === "hidden" || p.hide?.includes("name")).flatMap(readsOf).filter((s) => def.sources[s]?.kind === "files"));

/** A file's name, or its place in its source when the view hides names. The file is known by its id, not its path. */
export function itemLabel(def: ViewDefinition, hidden: ReadonlySet<string>, source: string, id: string, data?: SourceData): string {
  const declared = sourceOf(def, source), files = (data?.state === "ok" ? data.files : undefined) ?? (declared?.kind === "files" ? declared.files : []);
  const at = files.findIndex((f) => f.id === id);
  if (at < 0) return "";
  return hidden.has(source) ? String(at + 1) : files[at].path.slice(files[at].path.lastIndexOf("/") + 1);
}

/** The records field that ties a record to an item of `of`. */
export const linkField = (def: ViewDefinition, records: string, of: string): string | undefined => {
  const src = sourceOf(def, records);
  return src?.kind === "records" ? Object.entries(src.fields).find(([, f]) => f.type === "item" && f.of === of)?.[0] : undefined;
};

/** What the person reads for a stored value: an option's label, an item's name or place, the value itself otherwise. */
export function shown(def: ViewDefinition, hidden: ReadonlySet<string>, field: FieldDef | undefined, value: unknown, sources?: Readonly<Record<string, SourceData>>): string {
  if (value === undefined || value === null || value === "" || typeof value === "boolean") return "";
  if (field?.type === "items" && field.of && Array.isArray(value)) return value.map((v) => itemLabel(def, hidden, field.of!, String(v), sources?.[field.of!])).join(", ");
  if (field?.type === "choice") return field.options?.map(optionOf).find((o) => o.value === value)?.label ?? String(value);
  if (field?.type === "item" && field.of && typeof value === "string") return itemLabel(def, hidden, field.of, value, sources?.[field.of]);
  return String(value);
}

/** A source after the core confirmed an edit: the new version and the saved record, nothing guessed. */
export function confirmed(data: SourceData | undefined, change: ViewChange, result: Extract<ViewEditResult, { ok: true }>): SourceData {
  const records = data?.state === "ok" ? data.records ?? [] : [];
  const next = change.add ? (result.record ? [...records, result.record] : records)
    : change.set ? records.map((r) => (r.id === change.set!.record ? result.record ?? { ...r, ...change.set!.values } : r))
    : records.filter((r) => r.id !== change.remove?.record);
  return { state: "ok", version: result.version, records: next };
}
