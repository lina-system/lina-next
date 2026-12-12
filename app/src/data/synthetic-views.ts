// The core's side of the views contract (#26, docs/api/goals.yaml), kept in memory for the synthetic source and the app's
// tests: one version per source, `base` checked on every edit, one answer per request id, access only from `can`, a
// files source's file unusable when its version is null. It starts from the two shared examples as they are
// (fixtures/views), so the app and the core are checked against the same documents.
import compareJson from "../fixtures/views/view-compare-three-files.json" with { type: "json" };
import queueJson from "../fixtures/views/view-empty-review-queue.json" with { type: "json" };
import type { Action, DeskRef, SourceData, ViewDefinition, ViewEdit, ViewEditResult, ViewFile, ViewOpen, ViewRecord, ViewSummary } from "../views/view-model";

export const VIEW_EXAMPLES = { queue: queueJson as unknown as ViewDefinition, compare: compareJson as unknown as ViewDefinition } as const;
type Can = Record<string, ("read" | Action)[]>;
const ALL: ("read" | Action)[] = ["read", "add", "set", "remove"];
const filesOf = (def: ViewDefinition, source: string, gone: readonly string[] = []): ViewFile[] => {
  const s = def.sources[source];
  return s?.kind === "files" ? s.files.map((f) => ({ ...f, version: gone.includes(f.id) ? null : `v1:${f.id}` })) : [];
};

/** The comparison's data as the contract's GET example answers it (calls.json): one pick, one note, the third mix gone. */
export const VIEW_EXAMPLE_DATA: Record<string, SourceData> = {
  mixes: { state: "ok", files: filesOf(VIEW_EXAMPLES.compare, "mixes", ["f_c3"]) },
  pick: { state: "ok", version: "v1:pick:0", records: [{ id: "one", chosen: "f_b2" }] },
  notes: { state: "ok", version: "v1:notes:0", records: [{ id: "r_4be19c", item: "f_b2", at: "1:12", note: "the vocal sits better" }] },
};

/** Where the core keeps a definition: under its goal's folder, or under `views` (#26). */
const placeOf = (def: ViewDefinition): DeskRef => {
  const records = Object.values(def.sources).find((s) => s.kind === "records"), repo = records?.kind === "records" ? records.file.repo : "inbox";
  return { repo, path: `${def.goal ?? "views"}/${def.id}/view.json` };
};

export class SyntheticViews {
  readonly edits: ViewEdit[] = [];
  private readonly answered = new Map<string, { source: string; answer: ViewEditResult }>();
  private readonly kept = new Map<string, { definition: ViewDefinition; data: Record<string, SourceData>; can: Can }>();
  private n = 0;
  /** How many of the next answers are lost on the way back, after the core has written. */
  lose = 0;
  /** How many of the next requests are lost on the way there, before the core sees them. */
  drop = 0;
  /** Edits wait on this before the core looks at them. */
  hold: Promise<void> | null = null;

  put(definition: ViewDefinition, data?: Record<string, SourceData>, can?: Can): this {
    const start = Object.fromEntries(Object.entries(definition.sources).map(([name, s]): [string, SourceData] => [name, s.kind === "files" ? { state: "ok", files: filesOf(definition, name) } : { state: "ok", version: `v1:${name}:0`, records: s.single ? [{ id: "one" }] : [] }]));
    this.kept.set(definition.id, { definition, data: { ...start, ...data }, can: can ?? Object.fromEntries(Object.keys(definition.sources).map((k) => [k, definition.sources[k].kind === "files" ? ["read"] : ALL])) });
    return this;
  }

  data(id: string, source: string): SourceData | undefined { return this.kept.get(id)?.data[source]; }

  list(): ViewSummary[] {
    return [...this.kept.values()].map(({ definition: d }) => ({ id: d.id, title: d.title, owner: d.owner, goal: d.goal, ...placeOf(d), version: "v1:def" }));
  }

  async open(id: string): Promise<ViewOpen> {
    const v = this.kept.get(id);
    return v ? { ok: true, view: { definition: v.definition, version: "v1:def", at: placeOf(v.definition), sources: { ...v.data }, can: { revise: false, sources: structuredClone(v.can) } } } : { ok: false, code: "unknown_view" };
  }

  /** The source's file deleted and made again: new records, a new version, and no memory of requests made to the old one. */
  recreate(id: string, source: string, records: ViewRecord[]): void {
    const v = this.kept.get(id)!;
    v.data = { ...v.data, [source]: { state: "ok", version: `v2:${source}:${(this.n += 1)}`, records } };
    for (const [request, a] of this.answered) if (a.source === source) this.answered.delete(request);
  }

  /** The owner takes back what this caller may do with a source. */
  revoke(id: string, source: string, left: ("read" | Action)[] = []): void {
    const v = this.kept.get(id)!;
    v.can[source] = left;
    if (!left.includes("read")) v.data = { ...v.data, [source]: { state: "denied" } };
  }

  /** A write by someone else: another device, another agent. */
  other(id: string, source: string, change: ViewEdit["change"]): ViewRecord | null { return this.apply(id, source, change); }

  private apply(id: string, source: string, change: ViewEdit["change"]): ViewRecord | null {
    const v = this.kept.get(id)!, now = v.data[source], records: ViewRecord[] = now?.state === "ok" ? [...((now.records ?? []) as ViewRecord[])] : [];
    let saved: ViewRecord | null = null;
    if (change.add) { saved = { id: `r_${(this.n += 1)}`, ...change.add.values }; records.push(saved); }
    else if (change.set) { const { record, values } = change.set, at = records.findIndex((r) => r.id === record); saved = { ...records[at], ...values, id: record }; records[at] = saved; }
    else if (change.remove) { const gone = change.remove.record; records.splice(records.findIndex((r) => r.id === gone), 1); }
    v.data = { ...v.data, [source]: { state: "ok", version: `v1:${source}:${(this.n += 1)}`, records } };
    return saved;
  }

  async edit(e: ViewEdit): Promise<ViewEditResult> {
    if (this.hold) await this.hold;
    if (this.drop > 0) { this.drop -= 1; throw new Error("request lost"); }
    // Sent again: the first answer as the core gives it now (#26), the source's current version and the record as it is.
    const first = this.answered.get(e.request_id);
    if (first) {
      const now = this.kept.get(e.id)?.data[e.source];
      if (!first.answer.ok || now?.state !== "ok") return first.answer;
      const id = first.answer.record?.id;
      return { ok: true, version: now.version ?? "", record: ((now.records ?? []) as ViewRecord[]).find((r) => r.id === id) ?? null };
    }
    this.edits.push(e);
    const v = this.kept.get(e.id), verb = Object.keys(e.change)[0] as Action;
    let r: ViewEditResult;
    if (!v) r = { ok: false, code: "unknown_view" };
    else {
      const now = v.data[e.source];
      if (!now || now.state === "missing") r = { ok: false, code: "source_missing", source: e.source };
      else if (now.state === "denied" || !v.can[e.source]?.includes(verb) || !v.definition.actions[e.source]?.includes(verb)) r = { ok: false, code: "not_allowed", source: e.source };
      else if ((now.version ?? "") !== e.base) r = { ok: false, code: "conflict", source: e.source, current: { version: now.version ?? "", records: (now.records ?? []) as ViewRecord[] } };
      else { const record = this.apply(e.id, e.source, e.change), after = v.data[e.source]; r = { ok: true, version: after.version ?? "", record }; }
    }
    this.answered.set(e.request_id, { source: e.source, answer: r });
    if (this.lose > 0) { this.lose -= 1; throw new Error("answer lost"); }
    return r;
  }
}
