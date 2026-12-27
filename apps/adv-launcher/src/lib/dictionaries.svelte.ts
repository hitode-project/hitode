import { call, invokeHost } from "./bridge";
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
  return call<Lookup>("dictionary_lookup", { text }, { length: 0, words: [] });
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
