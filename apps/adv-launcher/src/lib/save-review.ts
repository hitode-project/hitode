import type { SaveProfileView } from "./saves.svelte";

export function pendingLocations(profile: SaveProfileView): number {
  return profile.candidates.length + profile.registryKeys.filter((key) => !key.enabled).length;
}

export function hasTrackedSaves(profile: SaveProfileView): boolean {
  return profile.locations.some((item) => item.enabled) || profile.registryKeys.some((key) => key.enabled);
}
