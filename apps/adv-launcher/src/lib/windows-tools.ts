import { invokeHost } from "./bridge";
import { t } from "./i18n.svelte";

export const tools = {
  localeEmulator: { name: "Locale Emulator", file: "LEProc.exe" },
  lunaTranslator: { name: "LunaTranslator", file: "LunaTranslator.exe" },
  magpie: { name: "Magpie", file: "Magpie.exe" },
} as const;

export type Tool = keyof typeof tools;
export type ToolPaths = Partial<Record<Tool, string>>;
export type ToolAction = { kind: "list" } | { kind: "choose" | "remove" | "start"; tool: Tool };

export function windowsTools(action: ToolAction = { kind: "list" }) {
  return invokeHost<ToolPaths>("windows_tools", { action });
}

export async function globalLocaleEmulator(): Promise<string> {
  const path = (await windowsTools()).localeEmulator;
  if (!path) throw new Error(t("请先在「设置 → 外部工具」中选择 LEProc.exe。"));
  return path;
}
