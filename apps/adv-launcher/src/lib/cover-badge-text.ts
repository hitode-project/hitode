import { CORNERS, type BadgeKind } from "./cover-badges";
import { device } from "./device.svelte";
import { lastPlayedLabel, playTimeLabel } from "./format";
import { t } from "./i18n.svelte";
import type { IconName } from "./icons";
import { library } from "./library.svelte";
import { prefs } from "./prefs.svelte";
import type { Game } from "./types";

/** What a badge says about `game`; null without anything to say. */
export function badgeText(kind: BadgeKind, game: Game): string | null {
  switch (kind) {
    case "source": return game.offline === "unlinked" ? null : game.external ? t("外部") : t("本地");
    case "lastPlayed": return game.lastPlayed === null ? null : lastPlayedLabel(game.lastPlayed, library.now);
    case "playTime": return game.playMinutes > 0 ? playTimeLabel(game.playMinutes) : null;
    case "favorite": return game.favorite ? t("收藏") : null;
    case "none": return null;
  }
}

/** The storage mark: this device, or drives apart from it. */
export function storageIcon(external: boolean): IconName {
  return external ? "drives" : device.phone || device.touch ? "phone" : "laptop";
}

/** The icon a badge shows instead of its text. */
export function badgeIcon(kind: BadgeKind, game: Game): IconName | null {
  if (kind === "source") return game.offline === "unlinked" ? null : storageIcon(game.external);
  return kind === "favorite" ? "star" : null;
}

/** A cover's accessible name: `name`, then what its badges show. */
export function withBadges(name: string, game: Game): string {
  return [name, ...CORNERS.map(({ key }) => badgeText(prefs.coverBadges[key], game))].filter(Boolean).join("，");
}
