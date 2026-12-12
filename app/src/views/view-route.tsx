// A view opened from the Desk, a card or a goal: always by its id, so a moved folder or a new definition opens the same view.
import { useEffect, useMemo, useState } from "preact/hooks";
import type { Source } from "../data/source";
import { href, linkClick } from "../router";
import { agentName, Box, useApp } from "../ui/parts";
import type { Agent } from "./view-sharing";
import { VIEW_WORD } from "../words";
import type { ViewSummary } from "./view-model";
import { ViewScreen, type ViewHost } from "./view";

export const viewHost = (source: Source, agents?: readonly Agent[]): ViewHost => ({
  open: (id) => source.openView(id), edit: (e) => source.editView(e), file: (f) => source.deskFile(f.repo, f.path),
  access: { access: (f) => source.deskAccess(f), allow: (f, shown, agent, can) => source.allowAccess(f, shown, agent, can), revoke: (f, agent) => source.revokeAccess(f, agent) },
  ...(agents ? { agents } : {}),
});

export function ViewRoute({ id }: { id: string }) {
  const { store, model } = useApp(), names = model.agents.map((a) => `${a.id}\0${agentName(model, a.id)}`).join("\n");
  const host = useMemo(() => viewHost(store.source, model.agents.map((a) => ({ id: a.id, name: agentName(model, a.id) || a.id }))), [store, names]);
  return <ViewScreen id={id} io={host} />;
}

/** Every view the person may know of, from the core's list; `null` while it is read or when it cannot be. */
export function useViews(): readonly ViewSummary[] | null {
  const { store } = useApp(), [views, setViews] = useState<readonly ViewSummary[] | null>(null);
  useEffect(() => { let live = true; void store.source.views().then((r) => live && setViews(r.ok ? r.views : null), () => live && setViews(null)); return () => { live = false; }; }, [store]);
  return views;
}

export function ViewRows({ views }: { views: readonly ViewSummary[] }) {
  const { selected } = useApp();
  return <ul class="rows view-list">{views.map((v) => { const to = href({ name: "view", id: v.id }); return <li key={v.id} class="row"><a href={to} class="desk-row" aria-current={selected === to ? "page" : undefined} onClick={linkClick} data-testid="view-row"><span class="desk-name">{v.title}</span></a></li>; })}</ul>;
}

/** A goal's views, among its results: the same views the Desk lists, opened by id. */
export function GoalViews({ goal }: { goal: string }) {
  const mine = useViews()?.filter((v) => v.goal === goal) ?? [];
  return mine.length ? <Box title={VIEW_WORD.views} testid="goal-views"><ViewRows views={mine} /></Box> : null;
}

/** A view's card in its agent's chat (MessageRef kind `view`): the title it had when the card was written and the agent's
 *  one line on what it is for; it opens the newest view. */
export function ViewCard({ id, title, line }: { id: string; title?: string; line?: string }) {
  return (
    <a class="item-card view-card" href={href({ name: "view", id })} onClick={linkClick} data-testid="view-card" data-view={id}>
      <span class="view-card-mark" aria-hidden="true" />
      <span class="view-card-text"><span class="title one-line" data-testid="view-card-title">{title || VIEW_WORD.view}</span>{line ? <span class="sub one-line">{line}</span> : null}</span>
    </a>
  );
}
