import { invokeHost, preview } from "./bridge";
import type { Source } from "./metadata";
import type { Game } from "./types";
import { blankDraft, errorText, matchesTarget, workId, type Account, type Draft, type Remote, type Target, type Change } from "./play-records";

// Preview accounts and their lists never touch the network or use real tokens.
const samples = new Map<string, Remote>();
type BindingAction = "account" | "connect" | "disconnect";
export const bindings = $state<Record<Source, { account: Account | null; busy: BindingAction | null; locked: boolean; error: string }>>({
  nextmoe: { account: null, busy: null, locked: false, error: "" },
  bangumi: { account: null, busy: null, locked: false, error: "" },
  vndb: { account: null, busy: null, locked: false, error: "" },
});

export async function binding(source: Source, action: BindingAction, token?: string) {
  const slot = bindings[source];
  if (slot.busy) return;
  slot.busy = action;
  slot.error = "";
  try {
    if (!preview) {
      slot.account = await invokeHost<Account | null>("play_" + action, { source, token });
    } else if (action !== "account") {
      slot.account = action === "connect"
        ? { name: "Demo", revision: crypto.randomUUID(), id: "demo", persistent: false }
        : null;
    }
    slot.locked = false;
  } catch (error) {
    slot.locked = error === "storage";
    slot.error = errorText(error);
  } finally {
    slot.busy = null;
  }
}

export async function exchange(target: Target, minutes: number, expected?: Remote, change?: Change): Promise<Remote> {
  if (!preview) return invokeHost(change ? "play_send" : "play_read", { target, expected, change });
  if (target.revision !== bindings[target.source].account?.revision) throw "changed";
  const key = target.source + "/" + target.work;
  const row = samples.get(key) ?? {
    status: null, score: null, comment: null, private: null, minutes: null, notes: null,
    started: null, finished: null, recommend: null, spoiler: null, completion: null, aspects: null, labels: [],
  };
  if (change) {
    if (JSON.stringify(expected) !== JSON.stringify(row)) throw "conflict";
    switch (change.kind) {
      case "minutes": row.minutes = Math.max(row.minutes ?? 0, minutes); break;
      case "status":
        row.status = change.status;
        if (target.source === "bangumi") row.private ??= change.private;
        break;
      case "dates": row.started = change.started ?? row.started; row.finished = change.finished ?? row.finished; break;
      case "notes": row.notes = change.notes; break;
      case "rating":
        row.score = change.score;
        row.recommend = change.recommend ?? row.recommend;
        row.comment = change.comment ?? row.comment;
        row.spoiler = change.spoiler ?? row.spoiler;
        break;
    }
    samples.set(key, row);
  }
  return { ...row };
}

const key = (id: string) => (preview ? "preview." : "") + "adv-launcher.review." + id;
export function getDraft(game: Game): Draft {
  const draft = blankDraft(game.history);
  try { return { ...draft, ...JSON.parse(localStorage.getItem(key(game.id)) ?? "{}") }; }
  catch { return draft; }
}

export function saveDraft(id: string, draft: Draft): boolean {
  try {
    localStorage.setItem(key(id), JSON.stringify(draft));
    return true;
  } catch { return false; }
}

// Permissions contain a random binding revision and work ID, never a token.
// Re-linking either side invalidates the previous opt-in.
type Permission = { target: Target; pending: boolean };
const optKey = (id: string) => key(id) + ".minutes";
function permission(id: string): Permission | null {
  try { return JSON.parse(localStorage.getItem(optKey(id)) ?? "null"); }
  catch { return null; }
}
export function minutesState(target: Target) {
  const opt = permission(target.gameId);
  return opt && matchesTarget(opt.target, target) ? opt : null;
}

export function autoMinutes(target: Target, enabled: boolean, pending = false): boolean {
  try {
    if (enabled) localStorage.setItem(optKey(target.gameId), JSON.stringify({ target, pending }));
    else localStorage.removeItem(optKey(target.gameId));
    return true;
  } catch { return false; }
}

const uploading = new Set<string>();
export async function uploadMinutes(game: Game, retry = false): Promise<void> {
  if (preview || game.setup || uploading.has(game.id)) return;
  const opt = permission(game.id);
  if (!opt || (retry && !opt.pending)) return;
  const target = opt.target;
  if (!target || target.source !== "nextmoe" || target.gameId !== game.id ||
    !target.revision || !target.work || target.work !== workId(game, "nextmoe")) return;
  uploading.add(game.id);
  autoMinutes(target, true, true);
  try {
    await invokeHost("play_minutes", { target });
    if (minutesState(target)) autoMinutes(target, true);
  } catch (error) {
    if (error === "changed" && minutesState(target)) autoMinutes(target, false);
    // Offline requests remain pending until the next launch or online event.
  } finally {
    uploading.delete(game.id);
  }
}

// Save sync is independent of third-party review uploads.
// Only read combined counters once the host has applied the tracking change.
export const playtimeTracking = $state<{
  applied: boolean | undefined;
  failedTarget: boolean | undefined;
  retry: number;
}>({ applied: undefined, failedTarget: undefined, retry: 0 });

export interface PlaytimePreference {
  global: boolean;
  enabled: boolean;
  linked: boolean;
  minutes: number;
  total: number;
}

let previewGlobal = true;
const previewExcluded = new Set<string>();
export async function playtimePreference(game?: Game, enabled?: boolean): Promise<PlaytimePreference> {
  if (!preview) return invokeHost("play_history", { gameId: game?.id ?? null, enabled: enabled ?? null });
  if (enabled !== undefined) {
    if (!game) previewGlobal = enabled;
    else if (enabled) previewExcluded.delete(game.id);
    else previewExcluded.add(game.id);
  }
  const minutes = game?.playMinutes ?? 0;
  return {
    global: previewGlobal,
    enabled: !game || !previewExcluded.has(game.id),
    linked: !!game,
    minutes,
    total: minutes,
  };
}
