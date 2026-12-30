import { codepageLabel } from "./format";
import type { LocaleProfile } from "./locale-profiles";
import { invokeHost } from "./bridge";
import { t } from "./i18n.svelte";

export const tools = {
  localeEmulator: { name: "Locale Emulator", file: "LEProc.exe" },
  lunaTranslator: { name: "LunaTranslator", file: "LunaTranslator.exe" },
  magpie: { name: "Magpie", file: "Magpie.exe" },
} as const;

export type Tool = keyof typeof tools;
export const toolIds = Object.keys(tools) as Tool[];
type Choices = Partial<Record<Tool, boolean>>;

export function profileLabel(profile: LocaleProfile) {
  return profile.codepage ? `${profile.name} · ${codepageLabel(profile.codepage)} (${profile.codepage})` : profile.name;
}

export function launchLabel(tool: Tool) {
  return tool === "localeEmulator" ? t("使用 Locale Emulator 转区") : t("{0} 随游戏启动", tools[tool].name);
}

export type ToolSettings = {
  paths: Partial<Record<Tool, string>>;
  defaults: Choices;
  overrides: Choices;
};
export type ToolAction =
  | { kind: "list" }
  | { kind: "choose" | "remove" | "start"; tool: Tool }
  | { kind: "setLaunch"; tool: Tool; enabled: boolean | null };

export function windowsTools(action: ToolAction = { kind: "list" }, gameId?: string) {
  return invokeHost<ToolSettings>("windows_tools", { action, gameId });
}

export async function globalLocaleEmulator(): Promise<string> {
  const path = (await windowsTools()).paths.localeEmulator;
  if (!path) throw new Error(t("请先在「设置 → 外部工具」中选择 LEProc.exe。"));
  return path;
}
