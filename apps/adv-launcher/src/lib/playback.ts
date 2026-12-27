import { SYSTEM_DEFAULTS, TUNING_DEFAULTS, changed, resolveSystem, resolveTuning } from "./advanced";
import { loadGameSetup, GAME_DEFAULTS } from "./fake-settings";
import { fontReplacements } from "./font-setup";
import { resolveGameAudio } from "./game-audio";
import { debugging, prefs, type DisplayEffects } from "./prefs.svelte";
export function playback(gameId: string, exe?: string, effects?: Partial<DisplayEffects>) {
  const setup = loadGameSetup(gameId, 932);
  const display = effects ?? setup.overrides;
  const values = { scale: prefs.scale, ff: prefs.fastForward, ...GAME_DEFAULTS, ...setup.overrides };
  const audio = resolveGameAudio(setup, { volume: prefs.volume, muted: prefs.muted });
  const fontFamilies = fontReplacements(values, setup.fontMap);
  const tuning = changed(resolveTuning(prefs.tuning, setup.tuning), TUNING_DEFAULTS);
  const system = changed(resolveSystem(prefs.system, setup.system), SYSTEM_DEFAULTS);
  return {
    tuning: debugging.enabled || debugging.damage || Object.keys(tuning).length
      ? { ...tuning, debug: debugging.enabled, damage_overlay: debugging.damage } : undefined,
    system,
    scale: values.scale, customAspect: values.customAspect, customZoom: values.customZoom,
    dedither: (display.dedither ?? prefs.dedither) === "auto",
    displayProfile: display.displayProfile ?? prefs.displayProfile,
    volume: audio.volume, muted: audio.muted,
    toggle: values.ff === "toggle", pauseInBackground: prefs.pauseInBackground,
    discs: setup.discs, fontFiles: setup.fontFiles.map((file) => file.path), fontFamilies,
    smoothing: values.smooth === "game" ? null : values.smooth === "on",
    ...(exe ? { exe } : {}),
  };
}
