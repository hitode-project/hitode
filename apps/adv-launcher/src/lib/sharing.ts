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
