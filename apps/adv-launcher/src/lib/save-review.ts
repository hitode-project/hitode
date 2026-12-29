import type { SaveProfileView } from "./saves.svelte";

export function reviewItems(profile: SaveProfileView) {
  return [
    ...profile.candidates.map((item) => ({ type: "location" as const, item })),
    ...profile.registryKeys.filter((key) => !key.enabled).map((item) => ({ type: "registry" as const, item })),
  ];
}

export function hasTrackedSaves(profile: SaveProfileView): boolean {
  return profile.locations.some((item) => item.enabled) || profile.registryKeys.some((key) => key.enabled);
}
