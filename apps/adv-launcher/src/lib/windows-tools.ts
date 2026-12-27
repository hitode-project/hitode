import { invokeHost } from "./bridge";
import { t } from "./i18n.svelte";

export const tools = {
  localeEmulator: { name: "Locale Emulator", file: "LEProc.exe" },
  lunaTranslator: { name: "LunaTranslator", file: "LunaTranslator.exe" },
  magpie: { name: "Magpie", file: "Magpie.exe" },
} as const;

export type Tool = keyof typeof tools;
export const standalone = ["lunaTranslator", "magpie"] as const;
type Standalone = typeof standalone[number];
type Choices = Partial<Record<Standalone, boolean>>;
export type ToolSettings = {
  paths: Partial<Record<Tool, string>>;
  defaults: Choices;
  overrides: Choices;
};
export type ToolAction =
  | { kind: "list" }
  | { kind: "choose" | "remove" | "start"; tool: Tool }
  | { kind: "setLaunch"; tool: Standalone; enabled: boolean | null };

export function windowsTools(action: ToolAction = { kind: "list" }, gameId?: string) {
  return invokeHost<ToolSettings>("windows_tools", { action, gameId });
}

export async function globalLocaleEmulator(): Promise<string> {
  const path = (await windowsTools()).paths.localeEmulator;
  if (!path) throw new Error(t("请先在「设置 → 外部工具」中选择 LEProc.exe。"));
  return path;
}
