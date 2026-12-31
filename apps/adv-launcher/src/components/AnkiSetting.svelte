<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { ankiError, connectAnki } from "../lib/dictionaries.svelte";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import { expand } from "../lib/transitions";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let { busy = $bindable() }: { busy?: "import" | "delete" | "anki" | undefined } = $props();
  let error = $state("");

  async function setCards(ankiCards: boolean) {
    if (busy) return;
    error = "";
    if (ankiCards) {
      busy = "anki";
      try {
        await connectAnki();
      } catch (reason) {
        error = ankiError(reason);
        return;
      } finally {
        busy = undefined;
      }
    }
    setPref("ankiCards", ankiCards);
  }
</script>

<div class="row">
  {t("制作 Anki 卡片")}
  <SettingsSwitch touch={device.touch || device.phone} label={t("制作 Anki 卡片")} checked={prefs.ankiCards || busy === "anki"}
    onchange={setCards} />
</div>
<p class="hint">{device.windowsNative
  ? t("可从已保存的词表或查词结果制卡。请用 Anki 自带的同步在其他设备上复习。")
  : t("查词时可把单词、台词、译文和游戏截图加到 Anki。")}</p>
{#if prefs.ankiCards}
  <label class="row" transition:expand>
    {t("牌组")}
    <span class="field input-wrap"><input value={prefs.ankiDeck} autocapitalize="none" autocomplete="off" spellcheck="false"
      onchange={event => setPref("ankiDeck", event.currentTarget.value = event.currentTarget.value.trim() || "Hitode")} /></span>
  </label>
{/if}
{#if error}<p role="alert">{error}</p>{/if}

<style>
  .row { display: flex; align-items: center; justify-content: space-between; gap: var(--form-gap); min-height: var(--setting-row-height); }
  .field { flex: 0 1 240px; min-width: 0; }
  p { color: var(--fg3); font-size: var(--text-caption); line-height: 1.5; margin: 0; }
  [role="alert"] { color: var(--danger); }
</style>
