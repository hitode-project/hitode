import { commandQueue } from "./bridge";
import { gameOverrides, saveGameOverrides, type GameValues } from "./fake-settings";
import { filterOverride, setGameFilter } from "./upscaling.svelte";
import { library } from "./library.svelte";
import { prefs, savePrefs } from "./prefs.svelte";
import { mergedGlobals, portableGlobals, portableOverrides } from "./portable-settings";
import {
  exportPortableFile, importPortableFile, lanSync, portableState, publishPortable, pullPortable,
  setLibrarySyncEnabled, type PortableGameSettings, type PortableSyncResult,
} from "./save-sync.svelte";

export const portableSync = $state({ enabled: true, ready: false });
const enqueue = commandQueue();
let workKeys = $state.raw<Record<string, string>>({});

export function collectPortableSettings() {
  const games: Record<string, PortableGameSettings> = {};
  for (const { id, codepage, setup } of library.games) {
    const key = workKeys[id];
    if (!key || setup || games[key]) continue;
    if (codepage === 932 || codepage === 936 || codepage === 950) {
      const values = portableOverrides(gameOverrides(id));
      const filter = filterOverride(id);
      if (filter === undefined) delete values.filter;
      else values.filter = filter;
      games[key] = { codepage, overrides: values };
    }
  }
  return { global: portableGlobals(prefs), games };
}

type Snapshot = ReturnType<typeof collectPortableSettings>;
let lastApplied: Snapshot | undefined;
let lastSent = "";

function signature(settings: Snapshot) {
  const titles = library.games.map(g => [
    g.id, g.codepage, g.title, g.favorite, g.nsfw, g.customCover, g.works?.map(w => w.id), g.vndb?.id,
  ]);
  return JSON.stringify([settings, titles]);
}

export function applyPortableSettings(result: PortableSyncResult, before: Snapshot) {
  const merged = result.portableSettings;
  const now = collectPortableSettings();
  workKeys = result.workKeys;
  const changes = mergedGlobals(merged, before.global, now.global);
  if (changes.subtitleStyle) changes.subtitleStyle = { ...prefs.subtitleStyle, ...changes.subtitleStyle };
  if (Object.keys(changes).length) {
    Object.assign(prefs, changes);
    savePrefs();
  }
  const updates = new Map<string, { codepage: number; overrides: Partial<GameValues> }>();
  for (const [id, key] of Object.entries(workKeys)) {
    const game = library.get(id);
    const record = merged.games[key]?.value;
    if (!game || !record || JSON.stringify(before.games[key]?.overrides) !== JSON.stringify(now.games[key]?.overrides)) continue;
    // The host already applied the code page to the library. The upscaling
    // filter lives in its own reactive store, outside the run setup.
    const { filter, ...overrides } = portableOverrides(record.overrides);
    if (filterOverride(id) !== filter) setGameFilter(id, filter ?? "inherit");
    if (JSON.stringify(portableOverrides(gameOverrides(id))) !== JSON.stringify(overrides)) {
      updates.set(id, { codepage: game.codepage, overrides });
    }
  }
  saveGameOverrides(updates);
  lastApplied = collectPortableSettings();
}

async function readState() {
  const before = collectPortableSettings();
  const state = await portableState();
  portableSync.enabled = state.syncLibrary;
  if (state.syncLibrary) applyPortableSettings(state, before);
  else workKeys = state.workKeys;
  portableSync.ready = true;
}

async function publish(force = false) {
  if (!portableSync.enabled) return [];
  const before = collectPortableSettings();
  const sent = signature(before);
  if (!force && sent === lastSent) return [];
  const result = await publishPortable(before);
  if (portableSync.enabled && result.syncLibrary) {
    applyPortableSettings(result, before);
    lastSent = sent;
  }
  return result.errors;
}

export function syncPortable() {
  return enqueue(async () => {
    if (!portableSync.ready) await readState();
    if (!portableSync.enabled) return;
    // A new installation must read other devices before publishing its defaults.
    const before = lastApplied ?? collectPortableSettings();
    const result = await pullPortable(null);
    if (!result.syncLibrary || !portableSync.enabled) return;
    applyPortableSettings(result, before);
    result.errors.push(...await publish(true));
    return result;
  });
}

export function togglePortable(enabled: boolean) {
  return enqueue(async () => {
    await setLibrarySyncEnabled(enabled);
    portableSync.enabled = enabled;
    if (enabled) await readState();
  });
}

export function exportLibrary() {
  return enqueue(async () => {
    // Resolve newly added titles without replacing edits still in the debounce window.
    workKeys = (await portableState()).workKeys;
    return exportPortableFile(collectPortableSettings());
  });
}

export function importLibrary(path: string) {
  return enqueue(async () => {
    const before = lastApplied ?? collectPortableSettings();
    const result = await importPortableFile(path);
    applyPortableSettings(result, before);
    return result;
  });
}

export function startPortableSync(playing: () => boolean) {
  let visible = $state(!document.hidden);
  let lastPull = -Infinity;
  const visibility = () => { visible = !document.hidden; };
  document.addEventListener("visibilitychange", visibility);
  const silent = (task: Promise<unknown>) => void task.catch(() => {});
  silent(enqueue(readState));

  let previous: string | undefined;
  $effect(() => {
    if (!portableSync.ready || !portableSync.enabled) return;
    const next = signature(collectPortableSettings());
    if (previous === undefined) previous = next;
    if (next === previous) return;
    const timer = setTimeout(() => {
      previous = next;
      silent(enqueue(async () => {
        if (!portableSync.enabled) return;
        if (library.games.some(g => !workKeys[g.id])) {
          const state = await portableState();
          workKeys = state.workKeys;
        }
        await publish();
      }));
    }, 800);
    return () => clearTimeout(timer);
  });

  let peers: string[] | undefined;
  $effect(() => {
    if (!lanSync.loaded) return;
    const current = lanSync.status?.peers.map(peer => peer.deviceId) ?? [];
    const paired = peers && current.some(id => !peers!.includes(id));
    peers = current;
    if (paired && portableSync.enabled) {
      silent(lanSync.probe(true));
      silent(syncPortable());
    }
  });
  $effect(() => {
    if (!visible || playing() || !portableSync.enabled) return;
    const timer = setTimeout(() => {
      lastPull = performance.now();
      silent(syncPortable());
    }, Math.max(15_000, 300_000 - (performance.now() - lastPull)));
    return () => clearTimeout(timer);
  });
  return () => document.removeEventListener("visibilitychange", visibility);
}
