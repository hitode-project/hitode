import { crashReceipt, type Report, type ReportBase, type ReportReceipt, type ReportSettings } from "./report.ts";
import type { Game } from "./types";

// Stand-ins used only in a plain browser (`pnpm dev`), where there is no
// host. The browser preview never posts simulated reports to the service.

/** Deterministic 32-bit hash so every fake game gets stable fingerprints. */
function hash(text: string, seed: number): number {
  let h = 2166136261 ^ seed;
  for (const ch of text) h = Math.imul(h ^ (ch.codePointAt(0) ?? 0), 16777619);
  return h >>> 0;
}

/** What report_base would return for `game` on a desktop or an Android phone. */
export function fakeReportBase(game: Game, phone: boolean): ReportBase {
  const sha = Array.from({ length: 8 }, (_, i) => hash(game.id, i).toString(16).padStart(8, "0")).join("");
  const graphics = { api: "vulkan" as const, name: "Example GPU", vendor: "0x1234", device: "0x5678", driver: "1", tier: "bindless" };
  const settings: ReportSettings = { upscaler: "off", scaling: "fit", fast_forward: "hold", touch_mode: "direct", font_files: 0, font_overrides: 0, font_smoothing: null, discs: 0 };
  return {
    dedupe_key: [8, 9].map((seed) => hash(game.id, seed).toString(16).padStart(8, "0")).join(""),
    app: { version: "0.4.2", build: "a1b2c3d", channel: "preview" },
    platform: phone
      ? { os: "android", os_major: "15", model: "Example1,1", graphics, settings }
      : { os: "macos", os_major: "26", model: "Example1,1", graphics, settings },
    game: { exe_sha256: sha, exe_size: 600000 + (hash(game.id, 99) % 3000000), codepage: game.codepage, timestamp: 123, image_size: 8192 },
  };
}

export const previewReceipts: ReportReceipt[] = [];

export function fakeSubmit(gameId: string, report: Report, crashEnded?: number): void {
  if (crashEnded !== undefined && crashReceipt(previewReceipts, gameId, crashEnded)) return;
  previewReceipts.unshift({
    ...(crashEnded !== undefined ? { crashEnded } : {}),
    id: crypto.randomUUID(), gameId, created: Date.now(), issue: report.issues[0] ?? null, pending: false,
  });
}

/** The path save_report would answer with. */
export function fakeSavedPath(): string {
  return `[下载]/adv-report-${new Date().toISOString().slice(0, 10)}.json`;
}
