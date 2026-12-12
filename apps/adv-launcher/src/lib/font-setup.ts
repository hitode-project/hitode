/** A font file imported for one game, with the families it holds. */
export interface FontFile {
  path: string;
  /** Each face's family, in English when the font names one. */
  families: string[];
  /** The faces' other localized family names, which Windows also matches. */
  aliases?: string[];
}

export type FontSlot = "gothic" | "mincho" | "chinese";

/** The family names each replacement slot covers. */
export const SLOT_FAMILIES: Record<FontSlot, readonly string[]> = {
  gothic: ["ＭＳ ゴシック", "ＭＳ Ｐゴシック", "MS Gothic", "MS PGothic"],
  mincho: ["ＭＳ 明朝", "ＭＳ Ｐ明朝", "MS Mincho", "MS PMincho"],
  chinese: [
    "SimSun", "NSimSun", "SimHei", "Microsoft YaHei", "Microsoft YaHei UI", "宋体", "新宋体", "黑体", "微软雅黑",
    "MingLiU", "PMingLiU", "Microsoft JhengHei", "Microsoft JhengHei UI", "細明體", "新細明體", "微軟正黑體",
  ],
};

/** Imported font files as saved; setups from before families were kept list bare paths. */
export function fontFileList(saved: unknown): FontFile[] {
  if (!Array.isArray(saved)) return [];
  return saved.flatMap((item): FontFile[] => {
    if (typeof item === "string") return [{ path: item, families: [] }];
    if (item && typeof item === "object" && typeof item.path === "string") {
      const strings = (list: unknown) => (Array.isArray(list) ? list.filter((f): f is string => typeof f === "string") : []);
      return [{ path: item.path, families: strings(item.families), aliases: strings(item.aliases) }];
    }
    return [];
  });
}

/** Font names compare as Windows compares them, ignoring case. */
const key = (family: string) => family.toLowerCase();

/**
 * The replacements a run applies, by requested family: each slot's families
 * to the slot's choice, then the player's own entries. A slot leaves out a
 * family that the file holding its choice also holds, so an imported
 * collection keeps each of its faces.
 */
export function fontReplacements(
  choices: Record<FontSlot, string>,
  files: readonly FontFile[],
  own: Record<string, string> = {},
): Record<string, string> {
  const replacements: Record<string, string> = {};
  for (const slot of Object.keys(SLOT_FAMILIES) as FontSlot[]) {
    const choice = choices[slot];
    if (!choice.startsWith("font:")) continue;
    const target = choice.slice(5);
    const names = (file: FontFile) => [...file.families, ...(file.aliases ?? [])];
    const holders = files.filter((file) => names(file).some((family) => key(family) === key(target)));
    for (const family of SLOT_FAMILIES[slot]) {
      if (holders.some((file) => names(file).some((held) => key(held) === key(family)))) continue;
      replacements[family] = target;
    }
  }
  for (const [family, target] of Object.entries(own)) {
    for (const slotFamily of Object.keys(replacements)) {
      if (key(slotFamily) === key(family)) delete replacements[slotFamily];
    }
    replacements[family] = target;
  }
  return replacements;
}
