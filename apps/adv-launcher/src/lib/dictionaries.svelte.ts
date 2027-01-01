import type { Card } from "./anki";
import { call, invokeHost } from "./bridge";
import { device } from "./device.svelte";
import type { Dictionary, Lookup } from "./dictionary";
import { t } from "./i18n.svelte";

/** The dictionaries on this device, in the order lookups show them. */
export const dictionaries = $state<{ items: Dictionary[] }>({ items: [] });

export async function loadDictionaries(): Promise<void> {
  dictionaries.items = await call<Dictionary[]>("dictionary_list", {}, []);
}

/** Ask for an archive and import it. Nothing changes if the player picks none. */
export async function importDictionary(): Promise<void> {
  const items = await invokeHost<Dictionary[] | null>("dictionary_import");
  if (items) dictionaries.items = items;
}

export async function deleteDictionary(id: string): Promise<void> {
  dictionaries.items = await invokeHost<Dictionary[]>("dictionary_delete", { id });
}

export function lookUp(text: string): Promise<Lookup> {
  return call<Lookup>("dictionary_lookup", { text }, { words: [] });
}

/** Whether the local Anki app can take cards. */
export function ankiSupported(): boolean {
  return device.platform === "windows" || device.platform === "macos" || device.platform === "android";
}

/** Check that Anki can take cards. Android asks for AnkiDroid's permission. */
export function connectAnki(): Promise<void> {
  return invokeHost("anki_connect");
}

/** Returns false if Anki already has the word. */
export function addCard(card: Card, deck: string): Promise<boolean> {
  return invokeHost<boolean>("anki_add", { card, deck });
}

export function ankiError(error: unknown): string {
  switch (error) {
    case "unreachable": return t("连不上 Anki。请打开 Anki，并安装 AnkiConnect 插件（代码 {0}）。", "2055492159");
    case "missing": return t("没有找到 AnkiDroid。请先安装它，并在它的高级设置中启用 API。");
    case "permission": return t("请允许 Hitode 访问 AnkiDroid。");
    default: return t("无法添加到 Anki，请打开它检查后重试。");
  }
}

export function dictionaryError(error: unknown): string {
  switch (error) {
    case "format": return t("这不是 Yomitan 格式的词典。");
    case "version": return t("不支持这个词典的格式版本，请下载第 3 版格式的词典。");
    case "size": return t("词典太大，无法导入。");
    case "empty": return t("词典里没有词条。");
    case "storage": return t("无法保存词典，请检查剩余空间。");
    default: return t("词典操作失败：{0}", String(error));
  }
}
