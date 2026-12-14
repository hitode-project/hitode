import { device } from "./device.svelte";
import { gamepad } from "./gamepad.svelte";

/** Whether this device has pen shortcuts to set: Apple Pencil on iOS, S Pen air actions on a Samsung. */
export function hasPenShortcuts(): boolean {
  return device.platform === "ios" || device.penAirActions;
}

/** The title of Settings' quick radial page, naming the pen where there is one. */
export function radialPageTitle(): string {
  return hasPenShortcuts() ? "快捷轮盘与触控笔" : "快捷轮盘";
}

/**
 * Whether Settings lists the quick radial page: where touch or a pen can open
 * the radial, or a controller has been connected.
 */
export function showRadialSettings(): boolean {
  return device.touch || hasPenShortcuts() || gamepad.showInSettings;
}
