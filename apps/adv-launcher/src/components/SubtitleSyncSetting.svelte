<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { publishSubtitles, subtitleSyncFailed } from "../lib/fake-settings";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  const id = $props.id();
  const label = $derived(t("同步词表与字幕设置"));

  function change(value: boolean) {
    setPref("syncSubtitles", value);
    publishSubtitles();
  }
</script>

<div class="sharing">
  <label for={id}>{label}</label>
  <SettingsSwitch {id} {label} touch={device.touch || device.phone} checked={prefs.syncSubtitles} onchange={change} />
</div>
<p>{t("默认随存档通过已配对的局域网设备或加密仓库同步全局和游戏词表、H-Code、来源与清洗规则。密钥、台词和自动翻译授权留在本机。")}</p>
{#if $subtitleSyncFailed}
  <p role="alert">{t("字幕同步设置未更新，请检查设备存储和词表大小。")}
    <button class="quiet" onclick={publishSubtitles}>{t("重试")}</button>
  </p>
{/if}

<style>
  .sharing { display: flex; align-items: center; justify-content: space-between; gap: 12px; min-height: 44px; font-size: 14px; }
  p { color: var(--fg3); margin: 0 0 10px; line-height: 1.5; font-size: 12px; }
  p[role="alert"] { color: var(--danger); }
  .quiet { color: var(--accent); }
</style>
