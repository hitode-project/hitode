<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
</script>

{#if device.platform === "ios"}
  <div class="row">
    <span class="t">
      <span>{t("导入时复制游戏文件夹")}</span>
      <span class="meta">{t("系统不允许直接读取游戏文件夹时使用")}</span>
    </span>
    <SettingsSwitch touch label={t("导入时复制游戏文件夹")} checked={prefs.copyImports} onchange={(v) => setPref("copyImports", v)} />
  </div>
{/if}

<style>
  .row {
    min-height: 56px;
    display: flex;
    align-items: center;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .t {
    flex: 1;
    min-width: 0;
    padding: 8px 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
    font-size: 14px;
    color: var(--fg);
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  :global(:root[data-device="phone"]) .t {
    font-size: 15px;
  }
</style>
