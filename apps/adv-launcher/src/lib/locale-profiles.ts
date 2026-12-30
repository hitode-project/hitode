import type { Codepage, ExeCandidate } from "./host";
import type { ToolSettings } from "./windows-tools";

export interface LocaleProfile {
  name: string;
  guid: string;
  location: string | null;
  codepage: Codepage | null;
}

export function supportsLocale(exes: ExeCandidate[], exe: string) {
  return exes.some(e => e.arch === "x86" && e.path.toLowerCase() === exe.toLowerCase());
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

// Preserve the selected variant when multiple locales use the same code page.
// Never replace an unlisted GUID, including while its configuration is unreadable.
export function profileForCodepage(profiles: LocaleProfile[], guid: string, enabled: boolean, codepage: Codepage) {
  if (!enabled) return;
  const selected = selectedProfile(profiles, guid);
  if (guid && !selected) return;
  if (selected?.codepage === codepage) return selected;
  return profiles.find(p => p.codepage === codepage);
}
