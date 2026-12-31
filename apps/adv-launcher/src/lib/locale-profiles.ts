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
  return profiles.find(profile => !profile.preset && profile.guid === target);
}
