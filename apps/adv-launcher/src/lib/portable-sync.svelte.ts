import { commandQueue } from "./bridge";
import { gameOverrides, loadGameSetup, saveGameSetup } from "./fake-settings";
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
      games[key] = { codepage, overrides: portableOverrides(gameOverrides(id)) };
    }
  }
  return { global: portableGlobals(prefs), games };
}

type Snapshot = ReturnType<typeof collectPortableSettings>;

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
  for (const [id, key] of Object.entries(workKeys)) {
    const game = library.get(id);
    const record = merged.games[key]?.value;
    if (!game || !record || JSON.stringify(before.games[key]?.overrides) !== JSON.stringify(now.games[key]?.overrides)) continue;
    const setup = loadGameSetup(id, game.codepage);
    const next = portableOverrides(record.overrides);
    if (JSON.stringify(portableOverrides(setup.overrides)) !== JSON.stringify(next)) {
      setup.overrides = next;
      saveGameSetup(id, setup);
    }
  }
}

async function readState() {
  const before = collectPortableSettings();
  const state = await portableState();
  portableSync.enabled = state.syncLibrary;
  if (state.syncLibrary) applyPortableSettings(state, before);
  else workKeys = state.workKeys;
  portableSync.ready = true;
}

async function publish() {
  const before = collectPortableSettings();
  if (!portableSync.enabled) return [];
  const result = await publishPortable(before);
  if (portableSync.enabled && result.syncLibrary) {
    applyPortableSettings(result, before);
  }
  return result.errors;
}

export function syncPortable() {
  return enqueue(async () => {
    if (!portableSync.ready) await readState();
    if (!portableSync.enabled) return;
    // A new installation must read other devices before publishing its defaults.
    const before = collectPortableSettings();
    const result = await pullPortable(null);
    if (!result.syncLibrary || !portableSync.enabled) return;
    applyPortableSettings(result, before);
    result.errors.push(...await publish());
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
    await readState();
    return exportPortableFile(collectPortableSettings());
  });
}

export function importLibrary(path: string) {
  return enqueue(async () => {
    const before = collectPortableSettings();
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
    const signature = collectPortableSettings();
    const ids = library.games.map(g => [g.id, g.codepage, g.title, g.favorite, g.nsfw, g.customCover, g.works?.map(w => w.id), g.vndb?.id]);
    const next = JSON.stringify([signature, ids]);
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
