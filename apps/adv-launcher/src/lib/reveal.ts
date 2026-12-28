import { inTauri } from "./bridge";
import { device } from "./device.svelte";
import { gameStorage } from "./game-storage.svelte";
import { revealDrive, revealPath } from "./host";
import { t } from "./i18n.svelte";
import { notice } from "./notice.svelte";
import type { Game } from "./types";

/** Whether the system file manager can show any path: only in the desktop app. */
export function canReveal(): boolean {
  return inTauri && (device.platform === "macos" || device.platform === "windows") && !device.phone;
}

/** Whether it can show a game's folder. On Android that covers shared storage, Hitode's own copies and drive C:. */
export function canRevealGame(): boolean {
  return canReveal() || (inTauri && device.platform === "android");
}

/** What the reveal action is called here: use the platform file manager’s name. */
export function revealLabel(): string {
  if (device.platform === "windows") return "在文件资源管理器中显示";
  return device.platform === "macos" ? "在访达中显示" : "在“文件”中显示";
}

function show(opened: Promise<void>): void {
  notice.error = "";
  opened.catch((error: unknown) => {
    console.error("opening a folder failed", error);
    notice.error = t("系统文件管理器无法打开此文件夹。");
  });
}

/** Shows drive C:, where games keep data outside their folders. */
export function revealC(): void {
  show(revealDrive());
}

/** Shows `path` in the system file manager. */
export function reveal(path: string): void {
  show(revealPath(path));
}

/** Shows a game's folder. A phone can open its private copies only through the host, which knows where they are. */
export function revealGame(game: Game): void {
  show(canReveal() ? revealPath(game.path) : gameStorage.reveal(game.id));
}
