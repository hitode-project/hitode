import { call, onHostEvent } from "./bridge";

/**
 * The overlay's locked Ctrl, a visual novel's skip held down by a quick
 * radial slot or a latching on-screen Ctrl (src-tauri/src/ctrl_lock.rs).
 * The host lets it go on its own: a touch on the game (which goes no
 * further), a controller's A or R1, or a pause. {@link onCtrlUnlocked}
 * tells each control to clear its lock.
 */
export function lockCtrl(locked: boolean): void {
  void call("game_lock_ctrl", { locked }, null).catch(() => {});
}

export function onCtrlUnlocked(handler: () => void): () => void {
  return onHostEvent("ctrl_unlocked", handler);
}

export function isCtrl(binding: { kind: string; vk?: number }): boolean {
  return binding.kind === "vk" && binding.vk === 0x11;
}
