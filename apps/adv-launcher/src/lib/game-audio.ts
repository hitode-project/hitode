/** Per-game audio preference stored alongside a game's run setup. */
export interface GameAudio {
  volume: number;
  muted: boolean;
}

export function clampVolume(value: number): number {
  if (!Number.isFinite(value)) return 70;
  return Math.max(0, Math.min(100, Math.round(value)));
}

/** Resolves a game's volume and mute state, falling back to launcher defaults. */
export function resolveGameAudio(
  saved: Partial<GameAudio> | null | undefined,
  fallback: GameAudio,
): GameAudio {
  const volume =
    typeof saved?.volume === "number" && Number.isFinite(saved.volume)
      ? clampVolume(saved.volume)
      : clampVolume(fallback.volume);
  const muted = typeof saved?.muted === "boolean" ? saved.muted : fallback.muted;
  return { volume, muted };
}
