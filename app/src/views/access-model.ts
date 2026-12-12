// lina#25 against the #26 contract v0.8 (docs/api/permissions.yaml): the owner allows an agent one Desk file at a time,
// to read or to edit, and takes it back. The app sends one call per file the person chose, for the file the screen
// showed, and then reads each file's access again, so what the screen reports is what the core holds: a file the call
// reached but whose answer was lost, a refusal in the middle, a file made again at its path, or a change by another
// device is told apart, and nothing beyond the chosen files and agent is written. A view's definition is never among
// the files; a file that is a goal's result is read by that goal's agent whatever is allowed, and is no allowance.
import type { components } from "../api/permissions.generated";
import type { DeskRef } from "./view-model";

type Schemas = components["schemas"];
export type AccessCan = Schemas["DeskAllow"]["can"];
export type Allowed = Schemas["DeskAccess"]["agents"][number];
export type AccessRefusal = "not_owner_device" | "unknown_repo" | "unknown_file" | "unknown_agent" | "invalid_access" | "file_replaced" | "failed";
/** `file` names the file at the path now; an allowance is sent for the file the screen showed. */
export type AccessRead = { readonly ok: true; readonly file: string; readonly agents: readonly Allowed[] } | { readonly ok: false; readonly code: AccessRefusal };
export type AccessWrite = { readonly ok: true } | { readonly ok: false; readonly code: AccessRefusal };
export interface AccessIO {
  access(file: DeskRef): Promise<AccessRead>;
  allow(file: DeskRef, shown: string, agent: string, can: AccessCan): Promise<AccessWrite>;
  revoke(file: DeskRef, agent: string): Promise<AccessWrite>;
}

/** What the person asked for one agent: an allowance, or none (taken back). */
export interface Want { readonly agent: string; readonly can: AccessCan | null }
/** A chosen file as the screen showed it: where it is, and which file was there. */
export interface Shown { readonly at: DeskRef; readonly file: string }
/** One chosen file after the calls, judged by what the core holds when read again. */
export type Outcome =
  | { readonly kind: "applied" }
  | { readonly kind: "already" }
  /** Another file is at the path than the one shown: nothing was sent for it, the person decides again. */
  | { readonly kind: "replaced" }
  | { readonly kind: "refused"; readonly code: AccessRefusal }
  | { readonly kind: "unknown" };
export interface FileResult { readonly at: DeskRef; readonly sent: boolean; readonly read: AccessRead | null; readonly outcome: Outcome }

const failed = { ok: false, code: "failed" } as const;
/** The agent's allowance: owner's or core's. A goal's result is read by its agent without one. */
export const allowanceOf = (read: AccessRead, agent: string): AccessCan | null | undefined => (read.ok ? read.agents.find((a) => a.agent === agent && a.by !== "goal")?.can ?? null : undefined);
export const byGoal = (read: AccessRead | null, agent: string) => Boolean(read?.ok && read.agents.some((a) => a.agent === agent && a.by === "goal"));

/** Each chosen file in turn: read, write only when it is still the file shown and differs, read again. A lost or
 *  refused call is judged by the second read alone, so a call that did reach the core shows as applied. */
export async function applyAccess(io: AccessIO, files: readonly Shown[], want: Want): Promise<readonly FileResult[]> {
  const results: FileResult[] = [];
  for (const { at, file } of files) {
    const before = await io.access(at).catch(() => failed);
    const held = allowanceOf(before, want.agent);
    if (!before.ok || held === undefined) { results.push({ at, sent: false, read: null, outcome: { kind: "unknown" } }); continue; }
    if (before.file !== file) { results.push({ at, sent: false, read: before, outcome: { kind: "replaced" } }); continue; }
    if (held === want.can) { results.push({ at, sent: false, read: before, outcome: { kind: "already" } }); continue; }
    const wrote: AccessWrite = await (want.can === null ? io.revoke(at, want.agent) : io.allow(at, file, want.agent, want.can)).catch(() => failed);
    const after = await io.access(at).catch(() => failed), now = allowanceOf(after, want.agent);
    const outcome: Outcome = !after.ok || now === undefined ? { kind: "unknown" }
      : after.file !== file ? { kind: "replaced" }
      : now === want.can ? { kind: "applied" }
      : { kind: "refused", code: wrote.ok ? "failed" : wrote.code };
    results.push({ at, sent: true, read: after.ok ? after : null, outcome });
  }
  return results;
}

/** All of it, part of it, or none of it: never "done" while one chosen file does not hold what was asked. */
export function summary(results: readonly FileResult[]): "all" | "some" | "none" {
  const held = results.filter((r) => r.outcome.kind === "applied" || r.outcome.kind === "already").length;
  return held === 0 ? "none" : held === results.length ? "all" : "some";
}
