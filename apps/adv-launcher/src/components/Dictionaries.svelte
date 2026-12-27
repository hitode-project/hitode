<script lang="ts">
  import { onMount } from "svelte";
  import { device } from "../lib/device.svelte";
  import AnkiSetting from "./AnkiSetting.svelte";
  import { ankiSupported, deleteDictionary, dictionaries, dictionaryError, importDictionary, loadDictionaries } from "../lib/dictionaries.svelte";
  import type { Dictionary } from "../lib/dictionary";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import { storageSize } from "../lib/storage";
  import ActionConfirmation, { type Confirmation } from "./ActionConfirmation.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let busy = $state<"import" | "delete" | "anki">();
  let error = $state("");
  let confirming = $state.raw<Confirmation>();

  async function run(kind: "import" | "delete", act: () => Promise<void>) {
    busy = kind;
    error = "";
    try {
      await act();
    } catch (reason) {
      error = dictionaryError(reason);
    } finally {
      busy = undefined;
    }
  }

  function confirmDelete({ id, title }: Dictionary) {
    confirming = {
      text: t("删除词典「{0}」？", title),
      label: t("删除"),
      act: () => run("delete", () => deleteDictionary(id)),
    };
  }

  onMount(() => { void loadDictionaries().catch(reason => error = dictionaryError(reason)); });
</script>

<div class="dictionaries">
  {#if dictionaries.items.length && !device.windowsNative}
    <div class="row">
      {t("点击原文查词")}
      <SettingsSwitch touch={device.touch || device.phone} label={t("点击原文查词")} checked={prefs.subtitleStyle.lookup}
        onchange={lookup => setPref("subtitleStyle", { ...prefs.subtitleStyle, lookup })} />
    </div>
    <p class="hint">{t("开启后始终显示原文，锁定的字幕框也会接收点击。")}</p>
  {/if}
  {#if ankiSupported() && (device.windowsNative || dictionaries.items.length)}
    <AnkiSetting bind:busy />
  {/if}
  {#each dictionaries.items as item (item.id)}
    <div class="row item">
      <div>
        <strong>{item.title}</strong>
        <p class="hint">{t("{0} 条", (item.terms + item.details).toLocaleString())} · {storageSize(item.bytes)}</p>
        {#if item.attribution}<details class="hint"><summary>{t("来源与许可")}</summary>{item.attribution}</details>{/if}
      </div>
      <button class="quiet" disabled={!!busy} aria-label={t("删除词典「{0}」", item.title)} onclick={() => confirmDelete(item)}>{t("删除")}</button>
    </div>
  {:else}
    <p class="hint">{device.windowsNative
      ? t("导入 Yomitan 格式的 .zip 词典，即可粘贴原文离线查词。")
      : t("导入词典后，点击字幕原文即可离线查词。支持 Yomitan 格式的 .zip 词典，例如 Jitendex。")}</p>
  {/each}
  <button class="secondary" disabled={!!busy} onclick={() => run("import", importDictionary)}>
    {busy === "import" ? t("正在导入…") : t("导入词典")}
  </button>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</div>

{#if confirming}
  <ActionConfirmation request={confirming} busy={!!busy} onclose={() => confirming = undefined} />
{/if}

<style>
  .dictionaries { font-size: 13px; }
  .row { display: flex; align-items: center; justify-content: space-between; gap: 12px; min-height: 44px; }
  .item { padding: 8px 0; border-top: 1px solid var(--line); }
  .item > div { min-width: 0; overflow-wrap: anywhere; }
  strong { font-weight: 550; }
  p { margin: 0; }
  .hint { font-size: 12px; line-height: 1.5; color: var(--fg3); }
  details { white-space: pre-line; }
  summary { cursor: pointer; }
  .quiet { flex: none; min-height: 40px; padding: 0 6px; font-size: 13px; color: var(--accent); }
  .secondary { margin-top: 10px; font-size: 13px; }
  .error { margin-top: 8px; color: var(--danger); overflow-wrap: anywhere; }
</style>
