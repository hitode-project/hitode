/** A skin selects existing view structures independently. Its id is persisted. */
export interface Skin {
  readonly id: string;
  readonly label: string;
  readonly layout: "split" | "floating" | "immersive" | "collage";
  readonly panels: "plain" | "cards";
  readonly menu: "list" | "cards";
  readonly gridGap: number;
  readonly phoneGap: number;
  readonly backdrops: boolean;
}

const columns = {
  id: "columns", label: "经典", layout: "split", panels: "plain", menu: "list",
  gridGap: 24, phoneGap: 12, backdrops: false,
} as const satisfies Skin;

const floating = {
  id: "float", label: "浮光", layout: "floating", panels: "cards", menu: "cards",
  gridGap: 26, phoneGap: 12, backdrops: true,
} as const satisfies Skin;

// Gallery layouts own the full library canvas and share secondary surfaces.
const immersive = {
  ...floating, id: "immersive", label: "沉浸", layout: "immersive", backdrops: false,
  gridGap: 20,
} as const satisfies Skin;

const collage = {
  ...immersive, id: "collage", label: "拼贴", layout: "collage",
} as const satisfies Skin;

export const SKINS = [floating, columns, immersive, collage] as const satisfies readonly Skin[];
export const DEFAULT_SKIN = SKINS[0];
export type SkinId = (typeof SKINS)[number]["id"];
export const IMMERSIVE_BACKGROUNDS = [
  ["solid", "纯色"], ["light", "光"], ["beam", "斜光"], ["type", "字"],
] as const;
export type ImmersiveBackground = (typeof IMMERSIVE_BACKGROUNDS)[number][0];
export const BACKDROPS = [
  ["solid", "纯色"], ["tonal", "同色"], ["blended", "邻色"], ["warm", "冷暖"],
] as const;
export type Backdrop = (typeof BACKDROPS)[number][0];

export function resolveSkin(id: unknown) {
  return SKINS.find((skin) => skin.id === id) ?? DEFAULT_SKIN;
}

/** Both the Svelte views and the document selectors use this same preset. */
export function skinAttributes(skin: Skin, backdrop: Backdrop) {
  const raised = skin.panels === "cards" || skin.layout === "floating" || skin.menu === "cards" || skin.backdrops;
  return {
    skin: skin.id,
    layout: skin.layout,
    panels: skin.panels,
    material: raised ? "raised" : "flat",
    menu: skin.menu,
    backdrop: skin.backdrops ? backdrop : "none",
  };
}
