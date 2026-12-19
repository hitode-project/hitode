<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { metadataSources, sourceInfo } from "../lib/metadata.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  const source = $derived(sourceInfo(prefs.metadataSource));
  const automatic = $derived(t("导入时自动搜索 {0}", source.label));
</script>

<div class="row">
  {t("资料来源")}
  <SettingsSeg label={t("资料来源")} variant={device.touch ? "phone" : "page"} value={prefs.metadataSource}
    options={metadataSources} onpick={(v) => setPref("metadataSource", v)} />
</div>
<div class="row">
  {automatic}
  <SettingsSwitch touch={device.touch} label={automatic} checked={prefs.fetchVndb} onchange={(v) => setPref("fetchVndb", v)} />
</div>
<p>{t("自动搜索仅向 {0} 发送游戏名。封面版权属于原权利人。", source.host)}</p>

<style>
  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    min-height: 56px;
    gap: 8px;
    padding: 8px 0;
    box-sizing: border-box;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
  }
  :global([data-device="phone"]) .row { font-size: 15px; }
  p { margin: 6px 0 4px; font-size: 11px; line-height: 1.5; color: var(--fg3); }
</style>
