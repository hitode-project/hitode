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

export const companionTools = toolIds.filter(tool => tool !== "localeEmulator");

export function launchLabel(tool: Tool) {
  return t("{0} 随游戏启动", tools[tool].name);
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

// Older launches can explicitly request the shared path even on a matching code page.
export async function globalLocaleEmulator() {
  return (await windowsTools()).paths.localeEmulator;
}
