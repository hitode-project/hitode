import type { Codepage } from "./host";

export interface LocaleProfile {
  name: string;
  guid: string;
  location: string | null;
  codepage: Codepage | null;
  preset: boolean;
}

export function customLocaleProfiles(profiles: readonly LocaleProfile[]): LocaleProfile[] {
  return profiles.filter(profile => !profile.preset);
}

export function activeCustomProfile(
  profiles: readonly LocaleProfile[],
  guid: string | undefined,
  override: boolean | undefined,
): LocaleProfile | undefined {
  if (override === false || !guid) return undefined;
  const target = guid.trim().toLowerCase();
  return profiles.find(profile => !profile.preset && profile.guid.toLowerCase() === target);
}

export function validGuid(value: string): boolean {
  return /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(value.trim());
}

export interface NativeOptions {
  workingDirectory?: string;
  localeEmulator?: string;
  useGlobalLocale?: boolean;
  localeProfile?: string;
}

export function sharedLocale(options: NativeOptions = {}, guid = ""): NativeOptions {
  const next = { ...options };
  delete next.localeEmulator;
  delete next.useGlobalLocale;
  delete next.localeProfile;
  if (validGuid(guid)) next.localeProfile = guid.trim();
  return next;
}

const writes = new Map<string, Promise<void>>();

export function queueLaunchEdit(id: string, edit: () => Promise<void>) {
  const previous = writes.get(id) ?? Promise.resolve();
  const next = previous.then(edit, edit);
  writes.set(id, next);
  const done = () => { if (writes.get(id) === next) writes.delete(id); };
  next.then(done, done);
  return next;
}

export async function waitForLaunchEdits(id: string) {
  while (writes.has(id)) await writes.get(id);
}

/** Publish the local choice only after both host stores accepted it. */
export async function persistLocale(
  override: boolean | null, previous: boolean | null,
  codepage: Codepage | undefined, oldPage: Codepage,
  setOverride: (value: boolean | null) => Promise<void>,
  setPage: (value: Codepage) => Promise<void>,
  commit: () => void,
) {
  const changeTool = override !== previous;
  if (changeTool) await setOverride(override);
  let changedPage = false;
  try {
    if (codepage && codepage !== oldPage) {
      await setPage(codepage);
      changedPage = true;
    }
    commit();
  } catch (error) {
    try {
      if (changedPage) await setPage(oldPage);
    } finally {
      if (changeTool) await setOverride(previous);
    }
    throw error;
  }
}
