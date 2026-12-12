// lina#25, #26 v0.8: the owner lets one agent read or edit files a view's sources name, and takes that back, file by
// file, for the file each row showed. What a row shows is what the core answered when read, never what was sent.
import { useEffect, useState } from "preact/hooks";
import { VIEW_WORD } from "../words";
import { allowanceOf, applyAccess, byGoal, summary, type AccessCan, type AccessIO, type AccessRead, type FileResult } from "./access-model";
import { itemLabel, sourceFiles, type ViewDefinition, type ViewRead } from "./view-model";

export interface Agent { readonly id: string; readonly name: string }
const fileKey = (f: { repo: string; path: string }) => `${f.repo}/${f.path}`;
const CAN_WORD: Readonly<Record<AccessCan, string>> = { read: VIEW_WORD.canRead, edit: VIEW_WORD.canEdit };
const SUMMARY_WORD = { all: VIEW_WORD.shareAll, some: VIEW_WORD.shareSome, none: VIEW_WORD.shareNone } as const;

function resultWord(r: FileResult): string | null {
  if (r.outcome.kind === "applied" || r.outcome.kind === "already") return null;
  if (r.outcome.kind === "unknown") return VIEW_WORD.unchecked;
  if (r.outcome.kind === "replaced" || (r.outcome.kind === "refused" && r.outcome.code === "file_replaced")) return VIEW_WORD.fileReplaced;
  return r.outcome.code === "not_owner_device" ? VIEW_WORD.notOwnerDevice : VIEW_WORD.shareNone;
}

export function Sharing({ def, view, hidden, io, agents }: { def: ViewDefinition; view: ViewRead; hidden: ReadonlySet<string>; io: AccessIO; agents: readonly Agent[] }) {
  const others = agents.filter((a) => a.id !== def.owner);
  const files = sourceFiles(def).filter((s) => s.item === null || view.sources[s.source]?.files?.find((f) => f.id === s.item)?.version != null);
  const [agent, setAgent] = useState(others[0]?.id ?? "");
  const [chosen, setChosen] = useState<ReadonlySet<string>>(new Set());
  const [reads, setReads] = useState<Readonly<Record<string, AccessRead>>>({});
  const [results, setResults] = useState<readonly FileResult[] | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    if (!agent) return;
    let live = true;
    setResults(null);
    setReads({});
    void Promise.all(files.map(async (s) => [fileKey(s.file), await io.access(s.file).catch((): AccessRead => ({ ok: false, code: "failed" }))] as const))
      .then((read) => live && setReads(Object.fromEntries(read)));
    return () => { live = false; };
  }, [agent, io, def.id]);
  if (!others.length || !files.length) return null;

  const label = (s: (typeof files)[number]) => (s.item === null ? s.file.path.slice(s.file.path.lastIndexOf("/") + 1) : itemLabel(def, hidden, s.source, s.item, view.sources[s.source]));
  const apply = async (can: AccessCan | null) => {
    setBusy(true);
    // Each chosen file as this screen showed it. One it could not read is not sent, and counts as not known to hold it.
    const mine = files.filter((s) => chosen.has(fileKey(s.file)));
    const picked = mine.flatMap((s) => { const r = reads[fileKey(s.file)]; return r?.ok ? [{ at: s.file, file: r.file }] : []; });
    const unread = mine.flatMap((s): FileResult[] => (reads[fileKey(s.file)]?.ok ? [] : [{ at: s.file, sent: false, read: null, outcome: { kind: "unknown" } }]));
    const done = [...(await applyAccess(io, picked, { agent, can })), ...unread];
    setReads((n) => ({ ...n, ...Object.fromEntries(done.flatMap((r) => (r.read ? [[fileKey(r.at), r.read]] : []))) }));
    setResults(done);
    setBusy(false);
  };
  const resultOf = (key: string) => results?.find((r) => fileKey(r.at) === key);
  // Nothing is sent before each file was read: an allowance names the file this screen showed.
  const none = chosen.size === 0 || busy || files.some((s) => !reads[fileKey(s.file)]);
  return (
    <details class="view-sharing" data-testid="view-sharing">
      <summary>{VIEW_WORD.share}</summary>
      <label class="view-field"><span>{VIEW_WORD.agent}</span>
        <select value={agent} disabled={busy} onChange={(e) => { setAgent(e.currentTarget.value); setChosen(new Set()); }}>{others.map((a) => <option key={a.id} value={a.id}>{a.name}</option>)}</select>
      </label>
      <ul class="rows view-share-files">
        {files.map((s) => {
          const key = fileKey(s.file), read = reads[key], held = read ? allowanceOf(read, agent) : undefined, result = resultOf(key), word = result ? resultWord(result) : null;
          const shownNow = held === undefined ? VIEW_WORD.unchecked : held ? CAN_WORD[held] : byGoal(read, agent) ? VIEW_WORD.goalResult : "";
          return (
            <li key={key} class="row" data-testid="share-file">
              <label class="view-share-file">
                <input type="checkbox" checked={chosen.has(key)} disabled={busy} onChange={(e) => { const on = e.currentTarget.checked; setChosen((c) => { const n = new Set(c); if (on) n.add(key); else n.delete(key); return n; }); }} />
                <span class="title one-line">{label(s)}</span>
                <span class="sub" data-testid="share-now">{shownNow}</span>
              </label>
              {word ? <span class="write-error" data-testid="share-result">{word}</span> : null}
            </li>
          );
        })}
      </ul>
      <div class="view-share-actions">
        <button type="button" class="view-button" disabled={none} onClick={() => void apply("read")}>{VIEW_WORD.allowRead}</button>
        <button type="button" class="view-button" disabled={none} onClick={() => void apply("edit")}>{VIEW_WORD.allowEdit}</button>
        <button type="button" class="view-button is-quiet" disabled={none} onClick={() => void apply(null)}>{VIEW_WORD.revoke}</button>
      </div>
      {results ? <p class="sub" role="status" data-testid="share-summary">{SUMMARY_WORD[summary(results)]}</p> : null}
    </details>
  );
}
