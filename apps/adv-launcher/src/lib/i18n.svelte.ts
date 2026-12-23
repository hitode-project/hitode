import { prefs } from "./prefs.svelte";
import { messages } from "./messages";

export function locale(): "zh" | "ja" | "en" {
  if (prefs.language !== "auto") return prefs.language;
  const system = navigator.language.toLowerCase();
  return system.startsWith("zh") ? "zh" : system.startsWith("ja") ? "ja" : "en";
}

export function t(source: string, ...values: unknown[]): string {
  const language = locale();
  const entry = messages[source];
  // A key may lead with the sense it has, as in "选项|关闭": one Chinese word
  // can need two translations.
  const own = entry ? source.slice(source.indexOf("|") + 1) : source;
  const text = language === "zh" ? own : entry?.[language === "en" ? 0 : 1] ?? source;
  return text.replace(/\{(\d+)\}/g, (_, index: string) => String(values[Number(index)]));
}
