export type Access = "browse" | "play" | "download";
export interface Grant {
  gameId: string;
  access: Access;
  offered: boolean;
}

export interface Readiness {
  machine: string;
  codepage: number;
  opengl: boolean;
  disc: boolean;
  registry: boolean;
}

export function assessment(check: Readiness): string {
  if (check.machine === "x64" || check.opengl) return "建议在 Windows 游玩";
  if (check.machine !== "x86") return "兼容性未知";
  if (check.disc || check.registry) return "可能需要额外设置";
  return "可尝试跨端游玩";
}

export interface SharedGame {
  share: string;
  title: string;
  edition: string;
  available: boolean;
  access: Access;
  offered: boolean;
  readiness: Readiness;
}

export interface Catalog {
  games: SharedGame[];
  next: number | null;
}

interface Copy {
  edition?: string;
  updating?: boolean;
  kept: boolean;
  offline: boolean;
}

/** Match the server's permissions without treating a newer edition as an update request. */
export function sharedActions(item: SharedGame, copy?: Copy) {
  const allowed = item.available && item.access !== "browse" && item.readiness.machine === "x86";
  const outdated = !!copy && item.available && (copy.edition !== item.edition || !!copy.updating);
  const ready = !!copy && !copy.updating && (copy.offline || (allowed && !outdated));
  return {
    ready,
    add: allowed && !copy,
    update: allowed && outdated && !copy?.kept,
    release: allowed && outdated && !!copy?.kept,
    download: allowed && !outdated && item.access === "download" && !copy?.offline,
    confirm: allowed && !outdated && item.offered && item.access === "download" && !!copy?.offline,
  };
}
