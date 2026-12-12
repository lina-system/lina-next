import type { ComponentChildren } from "preact";
import { useEffect, useState } from "preact/hooks";
import type { DeskRepo } from "../api/client";
import { deskNodes, type DeskNode } from "../model/desk";
import { href, linkClick } from "../router";
import { FileIcon, FolderIcon } from "../ui/icons";
import { useApp } from "../ui/parts";
import { useViews, ViewRows } from "../views/view-route";
import { VIEW_WORD, W } from "../words";

export function DeskScreen() {
  const { store } = useApp(), [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  useEffect(() => { if (store.status("desk") !== "pending") void store.invalidate([["desk"]]); }, [store]);
  const tree = store.get("desk"), views = useViews();
  if (!tree) return <p class="empty">{store.status("desk") === "pending" ? W.loading : W.readFailed()}</p>;
  const toggle = (key: string) => setOpen((was) => { const n = new Set(was); if (!n.delete(key)) n.add(key); return n; });
  const nodes = (repo: DeskRepo, depth: number) => <Nodes repo={repo.repo} nodes={deskNodes(repo)} depth={depth} open={open} toggle={toggle} />;
  return (
    <div class="list desk" data-testid="screen-desk">
      {views?.length ? <section class="list-section" data-testid="desk-views"><h2 class="section-head"><span>{VIEW_WORD.views}</span></h2><ViewRows views={views} /></section> : null}
      <section class="list-section"><h2 class="section-head"><span>{W.deskInbox}</span></h2>{tree.inbox.entries.length ? <ul class="rows desk-tree">{nodes(tree.inbox, 0)}</ul> : <p class="empty">{W.empty}</p>}</section>
      {tree.areas.length ? (
        <section class="list-section">
          <h2 class="section-head"><span>{W.deskAreas}</span></h2>
          <ul class="rows desk-tree">
            {tree.areas.map(({ area, repos }) => {
              const key = `area:${area}`, own = repos.length === 1 && repos[0].repo === area;
              return (
                <Folder key={key} name={area} depth={0} open={open.has(key)} empty={own ? deskNodes(repos[0]).length === 0 : repos.length === 0} onToggle={() => toggle(key)}>
                  {own ? nodes(repos[0], 1) : repos.map((r) => <Folder key={`repo:${r.repo}`} name={r.repo} depth={1} open={open.has(`repo:${r.repo}`)} empty={deskNodes(r).length === 0} onToggle={() => toggle(`repo:${r.repo}`)}>{nodes(r, 2)}</Folder>)}
                </Folder>
              );
            })}
          </ul>
        </section>
      ) : null}
    </div>
  );
}

export function Nodes({ repo, nodes, depth, open, toggle }: { repo: string; nodes: readonly DeskNode[]; depth: number; open: ReadonlySet<string>; toggle: (key: string) => void }) {
  return <>{nodes.map((node) => { const key = `${repo}/${node.path}`; return node.kind === "folder" ? <Folder key={key} name={node.name} depth={depth} open={open.has(key)} empty={node.children.length === 0} onToggle={() => toggle(key)}><Nodes repo={repo} nodes={node.children} depth={depth + 1} open={open} toggle={toggle} /></Folder> : <File key={key} repo={repo} node={node} depth={depth} />; })}</>;
}

const Folder = ({ name, depth, open, empty, onToggle, children }: { name: string; depth: number; open: boolean; empty?: boolean; onToggle: () => void; children: ComponentChildren }) => (
  <li><button type="button" class="desk-row" style={{ "--depth": depth }} aria-expanded={open} onClick={onToggle}><FolderIcon /><span class="desk-name">{name}</span></button>{open ? <ul>{empty ? <li><p class="empty">{W.empty}</p></li> : children}</ul> : null}</li>
);

function File({ repo, node, depth }: { repo: string; node: DeskNode; depth: number }) {
  const { selected } = useApp(), to = href({ name: "file", repo, path: node.path });
  return <li><a href={to} class="desk-row" style={{ "--depth": depth }} aria-current={selected === to ? "page" : undefined} onClick={linkClick}><FileIcon /><span class="desk-name">{node.name}</span></a></li>;
}
