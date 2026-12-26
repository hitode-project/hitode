import { invokeHost, preview } from "./bridge";
import { coverPlan, coverUpscaleMode, forgetUpscales, maintainCovers, rebuildCover, storagePolicy } from "./cover-upscale.svelte";
import { needsCoverUpscale, type ActiveFilter } from "./cover-upscale-policy";
import { gameStorage } from "./game-storage.svelte";

export type CoverAction = "measure" | "smart" | "all" | { filter: ActiveFilter } | { game: { id: string; remove: boolean } };
export interface CoverStorage {
  originalBytes: number;
  unusedBytes: number;
  modelBytes: number;
  filters: Partial<Record<ActiveFilter, number>>;
  reclaimable: number;
  freed: number;
  removed: string[];
}

export function upscaleBytes(storage: CoverStorage) {
  return Object.values(storage.filters).reduce((sum, bytes) => sum + bytes, 0);
}

// Keep the preview consistent across the editor, model list and storage overview.
const MB = 1_048_576;
let unused = MB / 4;
let samples: { id: string; filter: ActiveFilter; bytes: number }[] = [
  { id: "g1", filter: "anime4k", bytes: MB },
  { id: "g1", filter: "cunny", bytes: MB / 2 },
  { id: "g2", filter: "fdat-detail", bytes: 1.25 * MB },
];

function simulate(action: CoverAction): CoverStorage {
  const game = typeof action === "object" && "game" in action ? action.game : null;
  const result: CoverStorage = {
    originalBytes: game ? 0 : 3 * MB, unusedBytes: game ? 0 : unused, modelBytes: 14 * MB,
    filters: {}, reclaimable: 0, freed: 0, removed: [],
  };
  if (action === "smart") {
    result.freed = unused;
    unused = result.unusedBytes = 0;
  }
  result.reclaimable = result.unusedBytes;
  samples = samples.filter(({ id, filter, bytes }) => {
    if (game && game.id !== id) return true;
    const plan = coverPlan(coverUpscaleMode(id));
    const stale = filter !== plan?.filter || !needsCoverUpscale(720, 960, plan.threshold);
    if (game?.remove || action === "all" || (action === "smart" && stale) ||
        (typeof action === "object" && "filter" in action && filter === action.filter)) {
      result.freed += bytes;
      return false;
    }
    result.filters[filter] = (result.filters[filter] ?? 0) + bytes;
    if (stale) result.reclaimable += bytes;
    return true;
  });
  return result;
}

export async function readCovers(action: CoverAction = "measure"): Promise<CoverStorage> {
  const run = async () => {
    const result = preview ? simulate(action) :
      await invokeHost<CoverStorage>("cover_storage", { action, policy: storagePolicy() });
    if (result.removed.length) forgetUpscales(result.removed);
    if (gameStorage.summary && result.freed) {
      gameStorage.summary.coverBytes = Math.max(0, gameStorage.summary.coverBytes - result.freed);
    }
    return result;
  };
  const measure = action === "measure" || (typeof action === "object" && "game" in action && !action.game.remove);
  if (measure) return run();
  return maintainCovers(async () => {
    try {
      return await run();
    } catch (error) {
      forgetUpscales();
      throw error;
    }
  });
}

export async function redoUpscale(id: string, cover: string) {
  if (!preview) return rebuildCover(id, cover);
  const plan = coverPlan(coverUpscaleMode(id));
  if (!plan) return false;
  if (!samples.some((s) => s.id === id && s.filter === plan.filter)) {
    samples.push({ id, filter: plan.filter, bytes: MB / 2 });
    if (gameStorage.summary) gameStorage.summary.coverBytes += MB / 2;
  }
  return true;
}
