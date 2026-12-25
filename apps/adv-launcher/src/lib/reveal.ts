import { isAndroidExternalPath } from "./android-storage";
import { inTauri } from "./bridge";
import { device } from "./device.svelte";
import { revealDrive, revealPath } from "./host";

export { isAndroidExternalPath };

/**
 * Whether the system file manager can show `path`: anything in the
 * desktop app; on Android, folders on external-storage volumes, not private copies.
 */
export function canReveal(path = ""): boolean {
  if (!inTauri) return false;
  if (device.platform === "macos" || device.platform === "windows") return !device.phone;
  return device.platform === "android" && isAndroidExternalPath(path);
}

/** Shows drive C:, where games keep data outside their folders. */
export function revealC(): void {
  revealDrive().catch((error: unknown) => console.error("reveal_drive failed", error));
}

/** What the reveal action is called here: use the platform file manager’s name. */
export function revealLabel(): string {
  if (device.platform === "windows") return "在文件资源管理器中显示";
  return device.platform === "macos" ? "在访达中显示" : "在“文件”中显示";
}

/** Shows `path` in the system file manager. */
export function reveal(path: string): void {
  revealPath(path).catch((error: unknown) => console.error("reveal_path failed", error));
}
