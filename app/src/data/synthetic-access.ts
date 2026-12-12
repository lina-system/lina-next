// The core's side of the v0.8 access calls (#26, docs/api/permissions.yaml), kept in memory for the app's tests: one
// allowance per agent and file, for the file at the path now (a file made again at the path is another, with none),
// allowing again replaces it, a goal's result is read by its agent and is no allowance, and every write can be
// refused, lost on the way, or answered after it was written with the answer lost.
import type { AccessCan, AccessIO, AccessRead, AccessRefusal, AccessWrite, Allowed } from "../views/access-model";
import type { DeskRef } from "../views/view-model";

type Fault = { readonly at: number; readonly kind: "refuse"; readonly code: AccessRefusal } | { readonly at: number; readonly kind: "drop" | "lose" }
  /** Another device changes something right after this write, before the caller reads again. */
  | { readonly at: number; readonly kind: "then"; readonly then: () => void };
const key = (f: DeskRef) => `${f.repo}\0${f.path}`;
type Held = { file: string; agents: Allowed[] };

export class SyntheticAccess implements AccessIO {
  private readonly held = new Map<string, Held>();
  /** Every write as the core took it, in order. */
  readonly writes: { readonly verb: "allow" | "revoke"; readonly at: DeskRef; readonly agent: string; readonly can?: AccessCan }[] = [];
  /** Faults by the number of the write (from 1) they hit. */
  faults: Fault[] = [];
  private n = 0;
  private made = 0;
  /** Reads fail while this is set. */
  unreadable = false;

  constructor(files: readonly DeskRef[], start: readonly (Omit<Allowed, "granted_at"> & { readonly at: DeskRef })[] = []) {
    for (const f of files) this.held.set(key(f), { file: this.fresh(), agents: [] });
    for (const { at, ...a } of start) this.held.get(key(at))!.agents.push({ ...a, granted_at: a.by === "goal" ? null : 1 });
  }
  private fresh() { return `file-${(this.made += 1)}`; }

  now(at: DeskRef, agent: string): AccessCan | null { return this.held.get(key(at))?.agents.find((a) => a.agent === agent && a.by !== "goal")?.can ?? null; }
  /** The file removed and made again at its path: another file, allowed to no one. */
  remake(at: DeskRef): void { this.held.set(key(at), { file: this.fresh(), agents: this.held.get(key(at))!.agents.filter((a) => a.by === "goal") }); }

  async access(at: DeskRef): Promise<AccessRead> {
    if (this.unreadable) throw new Error("read lost");
    const held = this.held.get(key(at));
    return held ? { ok: true, file: held.file, agents: held.agents.map((a) => ({ ...a })) } : { ok: false, code: "unknown_file" };
  }

  private async write(at: DeskRef, apply: (held: Held) => AccessWrite | void): Promise<AccessWrite> {
    const n = (this.n += 1), fault = this.faults.find((f) => f.at === n);
    if (fault?.kind === "drop") throw new Error("request lost");
    if (fault?.kind === "refuse") return { ok: false, code: fault.code };
    const held = this.held.get(key(at));
    if (!held) return { ok: false, code: "unknown_file" };
    const refused = apply(held);
    if (refused) return refused;
    if (fault?.kind === "then") fault.then();
    if (fault?.kind === "lose") throw new Error("answer lost");
    return { ok: true };
  }

  allow(at: DeskRef, shown: string, agent: string, can: AccessCan): Promise<AccessWrite> {
    return this.write(at, (held) => {
      if (held.file !== shown) return { ok: false, code: "file_replaced" };
      this.writes.push({ verb: "allow", at, agent, can });
      const i = held.agents.findIndex((a) => a.agent === agent && a.by !== "goal"), row: Allowed = { agent, can, by: "owner", granted_at: this.n };
      if (i < 0) held.agents.push(row); else held.agents[i] = row;
    });
  }

  revoke(at: DeskRef, agent: string): Promise<AccessWrite> {
    return this.write(at, (held) => {
      this.writes.push({ verb: "revoke", at, agent });
      held.agents = held.agents.filter((a) => a.agent !== agent || a.by === "goal");
    });
  }
}
