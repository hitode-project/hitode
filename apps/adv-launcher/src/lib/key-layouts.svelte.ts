import {
  defaultProfiles,
  defaultPenShortcuts,
  defaultRadialSlots,
  normalizeStoredKeyLayouts,
  type KeyProfile,
  type PenShortcutKind,
  type PenShortcuts,
  type RadialSlot,
  type RadialSlots,
  type StoredKeyLayouts,
} from "./key-layouts";

const KEY = "adv-launcher.key-layouts";

function load(): StoredKeyLayouts {
  try {
    const raw = localStorage.getItem(KEY);
    if (raw) return normalizeStoredKeyLayouts(JSON.parse(raw));
  } catch {
    // Storage may be unavailable; fall back to defaults.
  }
  return {
    profiles: defaultProfiles(),
    games: {},
    radial: defaultRadialSlots(),
    gameRadials: {},
    pen: defaultPenShortcuts(),
    gamePens: {},
  };
}

const store = $state<StoredKeyLayouts>(load());

export function saveKeyLayouts(): void {
  try {
    localStorage.setItem(KEY, JSON.stringify(store));
  } catch {
    // Not persisted this session.
  }
}

/** The quick radial a game uses: its own, or the one every game shares. */
export function radialSlots(gameId: string): RadialSlots {
  return store.gameRadials[gameId] ?? store.radial;
}

export function gameHasOwnRadial(gameId: string): boolean {
  return gameId in store.gameRadials;
}

/** Whether a game has its own radial or pen shortcuts. */
export function gameHasOwnShortcuts(gameId: string): boolean {
  return gameId in store.gameRadials || gameId in store.gamePens;
}

/** Drops a game's own radial and pen shortcuts: it follows the shared ones again. */
export function followSharedShortcuts(gameId: string): void {
  delete store.gameRadials[gameId];
  delete store.gamePens[gameId];
  saveKeyLayouts();
}

/** Gives a game its own radial, starting from the shared one, or drops it. */
export function setGameOwnRadial(gameId: string, own: boolean): void {
  if (own) store.gameRadials[gameId] = $state.snapshot(store.radial);
  else delete store.gameRadials[gameId];
  saveKeyLayouts();
}

/** The pen shortcuts a game uses (its own, or the shared ones); null for the shared ones. */
export function penShortcuts(gameId: string | null): PenShortcuts {
  return (gameId === null ? undefined : store.gamePens[gameId]) ?? store.pen;
}

/** Sets a shared pen shortcut (`gameId` null) or a game's own, made from the shared ones. */
export function setPenShortcut(gameId: string | null, kind: PenShortcutKind, slot: RadialSlot | null): void {
  if (gameId === null) {
    store.pen[kind] = slot;
  } else {
    store.gamePens[gameId] ??= $state.snapshot(store.pen);
    store.gamePens[gameId][kind] = slot;
  }
  saveKeyLayouts();
}

/** The radial every game without its own uses. */
export function sharedRadialSlots(): RadialSlots {
  return store.radial;
}

/**
 * Sets a slot of the shared radial (`gameId` null) or of a game's own,
 * which starts as a copy of the shared one.
 */
export function setRadialSlot(gameId: string | null, index: number, slot: RadialSlot | null): void {
  if (gameId === null) {
    store.radial[index] = slot;
  } else {
    store.gameRadials[gameId] ??= $state.snapshot(store.radial);
    store.gameRadials[gameId][index] = slot;
  }
  saveKeyLayouts();
}

export function keyProfiles(): KeyProfile[] {
  return store.profiles;
}

export function gameKeyProfileId(gameId: string): string | null {
  const id = store.games[gameId];
  return id && store.profiles.some((p) => p.id === id) ? id : null;
}

export function gameKeyProfile(gameId: string): KeyProfile | null {
  const id = gameKeyProfileId(gameId);
  return id ? (store.profiles.find((p) => p.id === id) ?? null) : null;
}

export function setGameKeyProfile(gameId: string, profileId: string | null): void {
  if (!profileId || !store.profiles.some((p) => p.id === profileId)) {
    delete store.games[gameId];
  } else {
    store.games[gameId] = profileId;
  }
  saveKeyLayouts();
}

export function forkKeyProfile(sourceId: string, name: string, gameId?: string): KeyProfile {
  const trimmed = name.trim().slice(0, 24);
  const source = store.profiles.find((p) => p.id === sourceId) ?? store.profiles[0] ?? defaultProfiles()[0]!;
  const id = `custom-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
  const copy: KeyProfile = {
    id,
    name: trimmed || `${source.name} 2`,
    opacity: source.opacity,
    autoDim: source.autoDim,
    items: $state.snapshot(source.items).map((it, idx) => ({
      ...it,
      id: `${id}-${idx}`,
    })),
  };
  store.profiles.push(copy);
  if (gameId) store.games[gameId] = copy.id;
  saveKeyLayouts();
  return store.profiles[store.profiles.length - 1]!;
}

export function deleteKeyProfile(profileId: string): void {
  const target = store.profiles.find((p) => p.id === profileId);
  if (!target || target.builtin) return;
  store.profiles = store.profiles.filter((p) => p.id !== profileId);
  const fallback = store.profiles[0]?.id;
  for (const [gid, pid] of Object.entries(store.games)) {
    if (pid === profileId) {
      if (fallback) store.games[gid] = fallback;
      else delete store.games[gid];
    }
  }
  saveKeyLayouts();
}
