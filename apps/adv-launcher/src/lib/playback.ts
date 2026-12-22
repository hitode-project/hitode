import { loadGameSetup, GAME_DEFAULTS } from "./fake-settings";
import { fontReplacements } from "./font-setup";
import { resolveGameAudio } from "./game-audio";
import { debugging, prefs } from "./prefs.svelte";
export function playback(gameId: string, exe?: string) {
  const setup = loadGameSetup(gameId, 932);
  const values = { scale: prefs.scale, ff: prefs.fastForward, ...GAME_DEFAULTS, ...setup.overrides };
  const audio = resolveGameAudio(setup, { volume: prefs.volume, muted: prefs.muted });
  const fontFamilies = fontReplacements(values, setup.fontMap);
  return {
    tuning: debugging.enabled || debugging.damage || Object.keys(prefs.tuning).length
      ? { ...prefs.tuning, debug: debugging.enabled, damage_overlay: debugging.damage } : undefined,
    scale: values.scale, customAspect: values.customAspect, customZoom: values.customZoom,
    volume: audio.volume, muted: audio.muted,
    toggle: values.ff === "toggle", pauseInBackground: prefs.pauseInBackground,
    discs: setup.discs, fontFiles: setup.fontFiles.map((file) => file.path), fontFamilies,
    smoothing: values.smooth === "game" ? null : values.smooth === "on",
    ...(exe ? { exe } : {}),
  };
}
