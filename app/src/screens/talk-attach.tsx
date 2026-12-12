import { useEffect, useRef, useState } from "preact/hooks";
import type { AgentTalkHistory, TalkPart } from "../api/client";
import { useApp } from "../ui/parts";
import { W } from "../words";

// What the owner attaches to a message besides its text: pictures and references (docs/design/chat.md, Composer).

/** The core refuses more than 20 MiB of pictures as sent, which is the data URLs' length. */
export const MAX_PICTURE_CHARS = 20 * 1024 * 1024;
const REFERENCE_DEBOUNCE_MS = 150;

export interface Picture { readonly id: number; readonly url: string; }
/** A view (lina#26) is sent by its id and shown by its title, which never goes to the core. */
export type Reference = { readonly kind: "file" | "url"; readonly target: string } | { readonly kind: "view"; readonly target: string; readonly title: string };
const nameOf = (reference: Reference) => (reference.kind === "view" ? reference.title : reference.target);
export interface Attached { readonly pictures: readonly Picture[]; readonly references: readonly Reference[]; }
export const NO_ATTACHED: Attached = { pictures: [], references: [] };
export const hasAttached = (attached: Attached) => attached.pictures.length > 0 || attached.references.length > 0;

/** In the order the core reads them: the text, then the pictures, then the references. */
export const partsOf = (text: string, attached: Attached): TalkPart[] => [
  ...(text ? [{ type: "text" as const, text }] : []),
  ...attached.pictures.map((picture) => ({ type: "image" as const, url: picture.url })),
  ...attached.references.map((reference) => ({ type: "reference" as const, kind: reference.kind, target: reference.target })),
];

/** What a sent message shows under its words: from what was sent, or from the history's `parts`. */
export type Shown =
  | { readonly kind: "sent-picture"; readonly url: string }
  | { readonly kind: "kept-picture"; readonly message: string; readonly position: number }
  | { readonly kind: "reference"; readonly reference: "file" | "url"; readonly target: string }
  | { readonly kind: "view"; readonly id: string }
  | { readonly kind: "file"; readonly name: string };

export const shownOfSent = (attached: Attached): Shown[] => [
  ...attached.pictures.map((picture): Shown => ({ kind: "sent-picture", url: picture.url })),
  ...attached.references.map((reference): Shown => (reference.kind === "view" ? { kind: "view", id: reference.target } : { kind: "reference", reference: reference.kind, target: reference.target })),
];

export function shownOfHistory(message: AgentTalkHistory["messages"][number]): Shown[] {
  let position = 0;
  return (message.parts ?? []).map((part): Shown => {
    if (part.type === "image" || part.type === "screen_capture") return { kind: "kept-picture", message: message.id, position: position++ };
    if (part.type === "file") return { kind: "file", name: part.name };
    // A view is named by its id (lina#26), which is never shown: the chip says only that the message is about a view.
    return part.kind === "view" ? { kind: "view", id: part.target } : { kind: "reference", reference: part.kind, target: part.target };
  });
}

let pictureIds = 0;
const readDataUrl = (file: File) => new Promise<string>((resolve, reject) => {
  const reader = new FileReader();
  reader.onload = () => resolve(String(reader.result));
  reader.onerror = () => reject(reader.error);
  reader.readAsDataURL(file);
});

/** The pictures among these files, as data URLs; one that cannot be read is left out. */
export async function readPictures(files: readonly File[]): Promise<string[]> {
  const read = await Promise.allSettled(files.filter((file) => file.type.startsWith("image/")).map(readDataUrl));
  return read.flatMap((each) => (each.status === "fulfilled" ? [each.value] : []));
}

/** Adds the pictures that fit under the core's limit; `refused` is true when one did not. */
export function withPictures(attached: Attached, urls: readonly string[]): { readonly attached: Attached; readonly refused: boolean } {
  let total = attached.pictures.reduce((sum, picture) => sum + picture.url.length, 0), refused = false;
  const added: Picture[] = [];
  for (const url of urls) {
    if (total + url.length > MAX_PICTURE_CHARS) { refused = true; continue; }
    total += url.length; added.push({ id: ++pictureIds, url });
  }
  return { attached: added.length ? { ...attached, pictures: [...attached.pictures, ...added] } : attached, refused };
}

export const withReference = (attached: Attached, reference: Reference): Attached =>
  attached.references.some((each) => each.kind === reference.kind && each.target === reference.target) ? attached : { ...attached, references: [...attached.references, reference] };

/** The word at the caret when it starts with `@`: where it stands in the text and what was typed after the `@`. */
export interface Mention { readonly start: number; readonly end: number; readonly query: string; }
export function mentionAt(text: string, caret: number): Mention | null {
  const at = Math.min(caret, text.length);
  let start = at, end = at;
  while (start > 0 && !/\s/.test(text[start - 1])) start -= 1;
  while (end < text.length && !/\s/.test(text[end])) end += 1;
  return start < at && text[start] === "@" ? { start, end, query: text.slice(start + 1, at) } : null;
}
const ADDRESS = /^https?:\/\/\S+$/i;
export const isAddress = (query: string) => ADDRESS.test(query);

/** The text without the `@word`, with one of the two spaces around it gone. */
export function withoutMention(text: string, mention: Mention): { readonly text: string; readonly caret: number } {
  const before = text.slice(0, mention.start);
  let after = text.slice(mention.end);
  if (/\s$/.test(before) && /^\s/.test(after)) after = after.slice(1);
  return { text: before + after, caret: before.length };
}

/** What the list offers for the word at the caret: the address typed, this agent's own views whose title holds the
 *  word (a view is named in its agent's conversation, lina#26), then the files the core lists for it. */
export function useReferenceEntries(agent: string, query: string | null): readonly Reference[] {
  const { store } = useApp(), [listed, setListed] = useState<readonly string[]>([]);
  const [views, setViews] = useState<readonly { readonly id: string; readonly title: string }[]>([]), mentioning = query !== null;
  const address = query !== null && isAddress(query);
  useEffect(() => {
    if (!mentioning) return;
    let current = true;
    void store.source.views().then((r) => { if (current) setViews(r.ok ? r.views.filter((v) => v.owner === agent).map(({ id, title }) => ({ id, title })) : []); }, () => current && setViews([]));
    return () => { current = false; };
  }, [store, agent, mentioning]);
  useEffect(() => {
    if (query === null || address) { setListed([]); return; }
    const abort = new AbortController();
    // The cleanup drops an answer that comes after a newer query was typed, so a slow older answer never replaces the list.
    let current = true;
    const timer = window.setTimeout(() => {
      void store.source.talkReferences(agent, query, abort.signal).then((result) => { if (current) setListed(result.kind === "data" ? result.data.files.map((file) => file.path) : []); });
    }, REFERENCE_DEBOUNCE_MS);
    return () => { current = false; window.clearTimeout(timer); abort.abort(); };
  }, [store, agent, query, address]);
  // Until the core answers for the word as it is now, only what was listed and still fits that word is offered, by the
  // core's own rule (the path holds the word, whatever its case). So Enter never names a file of an earlier word.
  const word = query?.toLowerCase() ?? "";
  const files = query === null || address ? [] : listed.filter((path) => path.toLowerCase().includes(word));
  const mine = query === null || address ? [] : views.filter((v) => v.title.toLowerCase().includes(word));
  return [...(address && query !== null ? [{ kind: "url" as const, target: query }] : []), ...mine.map((v) => ({ kind: "view" as const, target: v.id, title: v.title })), ...files.map((path) => ({ kind: "file" as const, target: path }))];
}

const Glyph = ({ d }: { d: string }) => <svg viewBox="0 0 24 24" aria-hidden="true"><path d={d} fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" /></svg>;
export const PictureGlyph = () => <Glyph d="M4 5h16v14H4zM4 16l5-5 4 4 3-3 4 4M9 9.5h.01" />;
const FileGlyph = () => <Glyph d="M7 3h7l4 4v14H7zM14 3v4h4" />;
const LinkGlyph = () => <Glyph d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1" />;
const CloseGlyph = () => <Glyph d="M6 6l12 12M18 6L6 18" />;
const ViewGlyph = () => <Glyph d="M4 4h16v16H4zM4 10h16M10 10v10" />;
const glyphOf = (kind: Reference["kind"]) => (kind === "url" ? <LinkGlyph /> : kind === "view" ? <ViewGlyph /> : <FileGlyph />);

function Chip({ kind, label, remove, testid }: { kind: Reference["kind"] | null; label: string; remove?: { readonly label: string; readonly onClick: () => void }; testid: string }) {
  return (
    <span class="talk-chip" data-testid={testid}>
      {kind ? glyphOf(kind) : null}
      <span class="talk-chip-name">{label}</span>
      {remove ? <button type="button" class="talk-chip-remove" aria-label={remove.label} onClick={remove.onClick}><CloseGlyph /></button> : null}
    </span>
  );
}

/** Above the text row, inside the composer: a small preview of each picture and a chip of each reference, each with its remove button. */
export function AttachedRow({ attached, onChange }: { attached: Attached; onChange: (next: Attached) => void }) {
  if (!hasAttached(attached)) return null;
  return (
    <div class="talk-attached" role="group" aria-label={W.talkAttached} data-testid="attach-row">
      {attached.pictures.map((picture, index) => (
        <div key={picture.id} class="talk-thumb" data-testid="attach-picture">
          <img src={picture.url} alt={W.talkPictureNo(index + 1)} />
          <button type="button" class="talk-thumb-remove" aria-label={W.talkRemovePicture(index + 1)} onClick={() => onChange({ ...attached, pictures: attached.pictures.filter((each) => each !== picture) })}><CloseGlyph /></button>
        </div>
      ))}
      {attached.references.map((reference) => (
        <Chip key={`${reference.kind}:${reference.target}`} kind={reference.kind} label={nameOf(reference)} testid="attach-chip"
          remove={{ label: W.talkRemoveReference(nameOf(reference)), onClick: () => onChange({ ...attached, references: attached.references.filter((each) => each !== reference) }) }} />
      ))}
    </div>
  );
}

/** The list above the field when the word at the caret starts with `@`. */
export function ReferenceList({ entries, active, onActive, onChoose }: { entries: readonly Reference[]; active: number; onActive: (index: number) => void; onChoose: (reference: Reference) => void }) {
  const current = useRef<HTMLLIElement>(null);
  useEffect(() => { current.current?.scrollIntoView?.({ block: "nearest" }); }, [active]);
  return (
    <ul class="talk-mention" role="listbox" id="talk-mention" aria-label={W.talkReferenceList} data-testid="mention-list">
      {entries.map((entry, index) => (
        <li key={`${entry.kind}:${entry.target}`} ref={index === active ? current : undefined} id={`talk-mention-${index}`} role="option" aria-selected={index === active} class={index === active ? "is-active" : undefined}
          data-testid="mention-option" onMouseDown={(event) => event.preventDefault()} onMouseMove={() => onActive(index)} onClick={() => onChoose(entry)}>
          {glyphOf(entry.kind)}<span class="talk-chip-name">{nameOf(entry)}</span>
        </li>
      ))}
    </ul>
  );
}

function KeptPicture({ agent, message, position, number }: { agent: string; message: string; position: number; number: number }) {
  const { store } = useApp(), [shown, setShown] = useState<string | "failed" | null>(null);
  useEffect(() => {
    const abort = new AbortController();
    let release: (() => void) | null = null;
    setShown(null);
    void store.source.talkImage(agent, message, position, abort.signal).then((image) => {
      if (abort.signal.aborted) { if (image.ok) image.release(); return; }
      if (image.ok) release = image.release;
      setShown(image.ok ? image.url : "failed");
    });
    return () => { abort.abort(); release?.(); };
  }, [store, agent, message, position]);
  if (shown === "failed") return <span class="talk-picture is-failed" role="img" aria-label={W.talkPictureFailed} data-testid="talk-picture-failed" />;
  if (shown === null) return <span class="talk-picture is-loading" role="img" aria-label={W.loading} aria-busy="true" data-testid="talk-picture-loading" />;
  return <img class="talk-picture" src={shown} alt={W.talkSentPicture(number)} decoding="async" data-testid="talk-picture" />;
}

/** The pictures and the references of a sent message, under its words. */
export function SentAttachments({ agent, shown }: { agent: string | null; shown: readonly Shown[] }) {
  const pictures = shown.filter((each) => each.kind === "sent-picture" || each.kind === "kept-picture"), chips = shown.filter((each) => each.kind === "reference" || each.kind === "file" || each.kind === "view");
  return (
    <div class="talk-sent" data-testid="talk-sent">
      {pictures.length ? (
        <div class="talk-pictures">
          {pictures.map((each, index) => each.kind === "sent-picture"
            ? <img key={index} class="talk-picture" src={each.url} alt={W.talkSentPicture(index + 1)} data-testid="talk-picture" />
            : each.kind === "kept-picture" && agent !== null ? <KeptPicture key={`${each.message}:${each.position}`} agent={agent} message={each.message} position={each.position} number={index + 1} /> : null)}
        </div>
      ) : null}
      {chips.length ? (
        <div class="talk-chips">
          {chips.map((each, index) => each.kind === "file" ? <Chip key={index} kind={null} label={each.name} testid="talk-chip" /> : each.kind === "reference" ? <Chip key={index} kind={each.reference} label={each.target} testid="talk-chip" /> : each.kind === "view" ? <Chip key={index} kind={null} label={W.talkViewReference} testid="talk-chip" /> : null)}
        </div>
      ) : null}
    </div>
  );
}
