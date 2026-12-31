import type { Codepage } from "./host";
import type { ToolSettings } from "./windows-tools";

export interface LocaleProfile {
  name: string;
  guid: string;
  location: string | null;
  codepage: Codepage | null;
}

// Mirror Settings::locale, including explicit off and pre-switch program paths.
export function localeEnabled(settings: ToolSettings, customPath: boolean) {
  return settings.overrides.localeEmulator ?? (customPath || !!settings.defaults.localeEmulator);
}

export function selectedProfile(profiles: LocaleProfile[], guid: string) {
  return profiles.find(p => p.guid === guid.toLowerCase());
}

export function chooseProfile(profiles: LocaleProfile[], guid: string,
  saveGuid: (guid: string) => void, setCodepage: (codepage: Codepage) => void | Promise<void>) {
  saveGuid(guid);
  const codepage = selectedProfile(profiles, guid)?.codepage;
  if (codepage) return setCodepage(codepage);
}
