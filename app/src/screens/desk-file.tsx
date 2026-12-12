import { useEffect, useState } from "preact/hooks";
import type { DeskFile, Source } from "../data/source";
import { docBlocks, type DocRules } from "../markdown";
import { kindLabel, previewOf, sizeLabel, type Preview } from "../model/desk";
import { blockFence } from "../report/blocks";
import { useApp } from "../ui/parts";
import { SEP } from "../words";
import { AudioPreview, fetchContent, PreviewStatus, useAddress, VideoPreview, type Content } from "./desk-media";
import { OfficePreview } from "./desk-office";
import { PdfPages } from "./desk-pdf";
import { Header } from "./details";

export function DeskFileScreen({ path, read }: { path: string; read: (source: Source) => Promise<DeskFile> }) {
  const { store } = useApp(), [file, setFile] = useState<DeskFile | null>(null);
  useEffect(() => { let live = true; void read(store.source).then((a) => live && setFile(a)); return () => { live = false; }; }, [store, path]);
  const name = path.slice(path.lastIndexOf("/") + 1), preview = previewOf(name), content = file?.ok ? (file.kind === "bytes" ? file.blob : file.url) : null;
  return (
    <article class="detail desk-file" data-testid="screen-file">
      <Header title={name} line={file?.ok ? [sizeLabel(file.size), kindLabel(name)].filter(Boolean).join(SEP) : null} />
      <PreviewStatus state={!file ? "loading" : !file.ok ? "failed" : "drawn"} />
      {preview && content !== null ? <Contents preview={preview} name={name} content={content} /> : null}
    </article>
  );
}

export function Contents({ preview, name, content }: { preview: Preview; name: string; content: Content }) {
  if (preview === "text" || preview === "markdown") return <TextPreview content={content} markdown={preview === "markdown"} />;
  if (preview === "image") return <ImagePreview name={name} content={content} />;
  if (preview === "pdf") return <PdfPages content={content} />;
  if (preview === "audio") return <AudioPreview content={content} />;
  if (preview === "video") return <VideoPreview content={content} />;
  return <OfficePreview kind={preview} content={content} />;
}

const RULES: DocRules = { fence: blockFence((l) => docBlocks(l, RULES)), image: (i, k) => <span key={k}>{i.alt}</span>, gallery: (imgs, k) => <span key={k}>{imgs}</span> };

function TextPreview({ content, markdown = false }: { content: Content; markdown?: boolean }) {
  const [read, setRead] = useState<{ readonly text: string | null } | null>(null);
  useEffect(() => {
    let live = true;
    void fetchContent(content).then((r) => r.text()).then((text) => live && setRead({ text }), () => live && setRead({ text: null }));
    return () => { live = false; };
  }, [content]);
  if (!read || read.text === null) return <PreviewStatus state={!read ? "loading" : "failed"} />;
  return markdown ? <div class="md report-body">{docBlocks(read.text, RULES)}</div> : <pre class="desk-text">{read.text}</pre>;
}

function ImagePreview({ name, content }: { name: string; content: Content }) {
  const url = useAddress(content), [failed, setFailed] = useState(false);
  return failed ? <PreviewStatus state="failed" /> : url ? <img class="desk-image" alt={name} src={url} onError={() => setFailed(true)} /> : null;
}
