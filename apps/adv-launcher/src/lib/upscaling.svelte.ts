import { t } from "./i18n.svelte";
import { prefs, type DisplayEffects, type Filter } from "./prefs.svelte";

export const filterOptions: { value: Filter; label: string }[] = [
  { value: "off", label: "关" },
  { value: "anime4k", label: "Anime4K" },
  { value: "cunny", label: "CuNNy" },
  { value: "artcnn", label: "ArtCNN" },
  { value: "k7", label: "k7_modernAnime" },
];

export function pictureSummary(filter: Filter, effects: Partial<DisplayEffects>): string {
  const active = [];
  if (filter !== "off") active.push(filter === "k7" ? "k7" : filterOptions.find((o) => o.value === filter)?.label);
  if ((effects.dedither ?? prefs.dedither) === "auto") active.push(t("去抖动"));
  switch (effects.displayProfile ?? prefs.displayProfile) {
    case "Trinitron": active.push("CRT"); break;
    case "Ccfl": active.push("CCFL"); break;
    case "WarmPaper": active.push(t("深夜暖纸")); break;
  }
  return active.join(" · ") || t("关");
}

const KEY = "adv-launcher.upscaling";
function load(): Record<string, Filter> {
  try {
    return JSON.parse(localStorage.getItem(KEY) ?? "{}");
  } catch {
    return {};
  }
}
const overrides = $state<Record<string, Filter>>(load());
export function filterOverride(id: string): Filter | undefined {
  return overrides[id];
}
export function gameFilter(id: string): Filter {
  return overrides[id] ?? prefs.filter;
}
export function setGameFilter(id: string, value: Filter | "inherit"): void {
  if (value === "inherit") delete overrides[id];
  else overrides[id] = value;
  localStorage.setItem(KEY, JSON.stringify(overrides));
}
