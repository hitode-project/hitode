<script lang="ts">
  import GlossaryAnki from "./GlossaryAnki.svelte";
  import { tick, untrack } from "svelte";
  import { device } from "../lib/device.svelte";
  import { getGameSyncInfo } from "../lib/save-sync.svelte";
  import { ankiTsv, vocabularyExport } from "../lib/vocabulary-export";
  import { invokeHost } from "../lib/bridge";
  import { publishSubtitles } from "../lib/fake-settings";
  import { dateEdits, globalVocabulary, mergeTables, original, saveGlobal } from "../lib/glossary";
  import { t } from "../lib/i18n.svelte";
  import { SOURCES, characterCatalog, type Linked } from "../lib/metadata";
  import { fetchCharacters } from "../lib/metadata-link.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { TranslationTarget, Vocabulary } from "../lib/translation";

  interface Props {
    target: TranslationTarget;
    game?: Linked | null | undefined;
    gameId?: string;
    source?: string;
    local?: Vocabulary;
    onsave?: (tables: Vocabulary) => void;
  }
  let { target, game, gameId, source = "", local, onsave }: Props = $props();
  let saved = $state(untrack(() => local ?? globalVocabulary(target.id)));
  let terms = $state(untrack(() => saved.terms));
  let names = $state(untrack(() => saved.names));
  let inherit = $state(untrack(() => saved.inherit !== false));
  let busy = $state(false);
  let includeGender = $state(false);
  let note = $state("");
  let editor: HTMLTextAreaElement;
  let nameEditor: HTMLTextAreaElement;
  const dirty = $derived(terms.trim() !== saved.terms || names.trim() !== saved.names || inherit !== (saved.inherit !== false));
  const catalog = $derived(characterCatalog(game, target.lang, prefs.sourceOrder));

  export async function addEntry(word: string, kind: "names" | "terms") {
    const field = kind === "names" ? nameEditor : editor;
    const table = field.value;
    const key = original(word);
    let pos: number | undefined;
    for (const row of table.matchAll(/[^\n]+/g)) {
      if (original(row[0]) !== key) continue;
      pos = row.index + row[0].length;
      break;
    }
    if (pos === undefined) {
      const next = (table.trimEnd() ? table.trimEnd() + "\n" : "") + word + " = ";
      if (kind === "names") names = next;
      else terms = next;
      await tick();
      pos = field.value.length;
    }
    field.focus();
    field.setSelectionRange(pos, pos);
  }

  async function transfer(action: "import" | "export" | "names") {
    busy = true;
    note = "";
    try {
      if (action === "names" && catalog) {
        const cast = await fetchCharacters(catalog);
        const merged = mergeTables({ terms, names }, {
          terms: "", names: cast.names.map(c => {
            const gender = c.gender === "f" ? t("女") : c.gender === "m" ? t("男") : "";
            return c.original + " = " + c.translated + (includeGender && gender ? " (" + gender + ")" : "");
          }).join("\n"),
        });
        const count = merged.names.split("\n").filter(Boolean).length - names.split("\n").filter(Boolean).length;
        names = merged.names;
        note = [
          (count || !cast.missed) && (count ? t("已添加 {0} 个人名，核对后保存。", count) : t("没有可添加的人名。")),
          cast.missed && t("有 {0} 个角色未能获取，可稍后再次导入。", cast.missed),
        ].filter(Boolean).join(" ");
      } else {
        const tables = await invokeHost<Vocabulary | null>("glossary_file", {
          export: action === "export" ? { terms, names } : null,
        });
        if (tables) {
          ({ terms, names } = mergeTables({ terms, names }, tables));
          note = t("已合并词表，核对后保存。");
        }
      }
    } catch {
      note = action === "names" ? t("无法获取人名，请稍后重试。") : t("词表文件读写失败，请检查 JSON 格式。");
    } finally {
      busy = false;
    }
  }

  async function exportWords(anki: boolean) {
    if (!save()) return;
    busy = true;
    note = "";
    try {
      const scope = gameId ? (await getGameSyncInfo(gameId)).workKey ?? "local:" + gameId : "global";
      const words = await vocabularyExport(scope, target.id, saved);
      const text = anki ? ankiTsv(words) : JSON.stringify(words, null, 2);
      if (!text) note = t("没有可导出的词条。");
      else if (await invokeHost<boolean>("export_vocabulary", { text, anki })) {
        note = anki ? t("在 Anki 中将首字段映射为 ID，重复导入时可更新已有词条。") : t("已保存");
      }
    } catch {
      note = t("无法保存词表。");
    } finally {
      busy = false;
    }
  }

  export function hasChanges() {
    return dirty;
  }

  function discard() {
    terms = saved.terms;
    names = saved.names;
    inherit = saved.inherit !== false;
    note = "";
  }

  export function save() {
    if (busy) return false;
    if (!dirty) return true;
    for (const field of [editor, nameEditor]) {
      const incomplete = /^[^=＝\n]+[=＝][ \t]*$/m.exec(field.value);
      if (!incomplete) continue;
      note = t("请补全译文或删除未完成的词条。");
      const pos = incomplete.index + incomplete[0].length;
      void tick().then(() => {
        field.focus();
        field.setSelectionRange(pos, pos);
      });
      return false;
    }
    const next = dateEdits(saved, { terms: terms.trim(), names: names.trim(), ...(inherit ? {} : { inherit }) });
    try {
      if (onsave) onsave(next);
      else {
        saveGlobal(target.id, next);
        publishSubtitles();
      }
      saved = next;
      note = t("已保存");
      return true;
    } catch {
      note = t("无法保存词表。");
      return false;
    }
  }
</script>

<div class="tables">
  <label><span>{t("术语表")}</span>
    <textarea bind:this={editor} rows="5" bind:value={terms} placeholder={t("原文 = 译文")} autocapitalize="none" spellcheck="false"></textarea>
  </label>
  <div>
    <div class="heading">
      <label for="translation-names">{t("人名表")}</label>
      {#if catalog}
        <button class="quiet" disabled={busy} onclick={() => transfer("names")}>
          {busy ? t("正在导入…") : t("从 {0} 导入", SOURCES[catalog.source].name)}
        </button>
      {/if}
    </div>
    <textarea id="translation-names" bind:this={nameEditor} rows="5" bind:value={names} placeholder={t("原名 = 译名（可附注性别、身份等）")} autocapitalize="none" spellcheck="false"></textarea>
  </div>
</div>
<div class="actions">
  {#if local}
    <label><input type="checkbox" bind:checked={inherit} />{t("继承全局词表")}</label>
  {/if}
  {#if catalog}
    <label><input type="checkbox" bind:checked={includeGender} disabled={busy} />{t("导入时附加性别")}</label>
  {/if}
  <button class="quiet" disabled={busy} onclick={() => transfer("import")}>{t("导入 JSON")}</button>
  <button class="quiet" disabled={busy} onclick={() => transfer("export")}>{t("导出 JSON")}</button>
  {#if device.windowsNative}
    <button class="quiet" disabled={busy} onclick={() => exportWords(true)}>{t("导出 Anki")}</button>
    <button class="quiet" disabled={busy} onclick={() => exportWords(false)}>{t("导出同步数据")}</button>
  {/if}
  {#if local && dirty}
    <button class="quiet" disabled={busy} onclick={discard}>{t("放弃修改")}</button>
  {/if}
  <button class="primary" disabled={busy || !dirty} onclick={save}>{t("保存")}</button>
</div>
{#if device.windowsNative && prefs.ankiCards && !dirty}
  {#key saved}<GlossaryAnki tables={saved} {source} />{/key}
{/if}
<p role="status">{note || (local ? t("{0} · 游戏词条优先，保存后随翻译请求发送。", target.label)
  : t("每行一条。保存后，使用此语言的游戏会随翻译请求发送全局词条。"))}</p>

<style>
  .tables { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--form-gap); }
  .heading, label span, .actions, .actions label { display: flex; gap: var(--label-gap); align-items: center; min-height: 38px; }
  .heading { justify-content: space-between; }
  .actions { flex-wrap: wrap; justify-content: flex-end; margin-top: var(--inline-gap); }
  .actions label { cursor: pointer; gap: var(--inline-gap); }
  .actions label:last-of-type { margin-inline-end: auto; }
  input { margin: 0; accent-color: var(--accent); width: 17px; height: 17px; }
  .quiet { color: var(--accent); font-size: var(--text-body); min-height: 38px; box-sizing: border-box; }
  textarea { display: block; box-sizing: border-box; width: 100%; padding: 10px 12px; line-height: 1.5;
    border: 0; border-radius: 10px; background: var(--field); resize: vertical; }
  textarea:focus { outline: 2px solid var(--accent); }
  p { font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); margin: 6px 0 10px; }
  :global([data-panels="cards"]) textarea { border-radius: var(--radius-control); }
  @container (max-width: 480px) { .tables { grid-template-columns: 1fr; } }
</style>
