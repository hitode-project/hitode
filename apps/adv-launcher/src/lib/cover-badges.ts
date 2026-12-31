/** What the corners of a library cover show. Free of runes, so tests load it. */
export const BADGE_KINDS = [
  { value: "none", label: "不显示" },
  { value: "source", label: "存储来源" },
  { value: "lastPlayed", label: "最后游玩" },
  { value: "playTime", label: "游玩时间" },
  { value: "favorite", label: "收藏" },
] as const;
export type BadgeKind = (typeof BADGE_KINDS)[number]["value"];

/** In reading order. `turn` rotates the arrow that points at the corner. */
export const CORNERS = [
  { key: "topLeft", label: "角标|左上", turn: 0 },
  { key: "topRight", label: "角标|右上", turn: 90 },
  { key: "bottomLeft", label: "角标|左下", turn: 270 },
  { key: "bottomRight", label: "角标|右下", turn: 180 },
] as const;
export type Corner = (typeof CORNERS)[number]["key"];
export type CoverBadges = Record<Corner, BadgeKind>;

export const DEFAULT_BADGES: CoverBadges = {
  topLeft: "none",
  topRight: "none",
  bottomLeft: "none",
  bottomRight: "none",
};

/** Saved choices, with the default for each corner that has no valid one. */
export function knownBadges(saved: unknown): CoverBadges {
  const badges = { ...DEFAULT_BADGES };
  if (typeof saved !== "object" || saved === null) return badges;
  for (const { key } of CORNERS) {
    const kind = (saved as Record<string, unknown>)[key];
    const known = BADGE_KINDS.find((item) => item.value === kind);
    if (known) badges[key] = known.value;
  }
  return badges;
}

/** Shows `kind` in `corner`. A kind has one place: the corner that had it takes what this one showed. */
export function placeBadge(badges: CoverBadges, corner: Corner, kind: BadgeKind): CoverBadges {
  const next = { ...badges };
  if (kind !== "none") {
    for (const { key } of CORNERS) if (next[key] === kind) next[key] = badges[corner];
  }
  next[corner] = kind;
  return next;
}
