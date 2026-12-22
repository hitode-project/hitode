<script lang="ts">
  import FailureReport from "../components/FailureReport.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { clearFailures, failures } from "../lib/failures.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { debugging } from "../lib/prefs.svelte";
  import { failureLabel } from "../lib/report-form.svelte";

  const touch = $derived(device.phone || device.touch);
  let confirming = $state(false);
</script>

<Subpage title={t("调试与诊断")} grouped>
  <section class="sec">
    <h2>{t("调试")}</h2>
    <div class="row">
      {t("高亮 GPU 重绘区域")}
      <SettingsSwitch {touch} label={t("高亮 GPU 重绘区域")} checked={debugging.damage} onchange={(v) => debugging.damage = v} />
    </div>
    <p>{t("在游戏画面上标出每帧更新的区域，用于排查闪烁和残影。")}</p>
    {#if device.platform === "macos" || device.platform === "android" || preview}
      <div class="row">
        {t("允许本地调试连接")}
        <SettingsSwitch {touch} label={t("允许本地调试连接")} checked={debugging.enabled} onchange={(v) => debugging.enabled = v} />
      </div>
      <p>{t("允许调试工具查看和控制游戏进程。")}</p>
    {/if}
    <p class="scope">{t("调试选项从下次启动游戏生效，退出启动器后自动关闭。")}</p>
  </section>
  <section class="sec">
    <div class="row">
      <h2>{t("最近的崩溃报告")}</h2>
      {#if failures.entries.length}
        {#if confirming}
          <button class="quiet" onclick={() => confirming = false}>{t("取消")}</button>
          <button class="quiet" onclick={() => { clearFailures(); confirming = false; }}>{t("确认清空")}</button>
        {:else}
          <button class="quiet" onclick={() => confirming = true}>{t("清空记录")}</button>
        {/if}
      {/if}
    </div>
    {#each failures.entries as entry, i (entry)}
      <details open={i === 0}>
        <summary>
          {library.get(entry.id)?.title ?? t("找不到这个游戏")}
          <p>{new Date(entry.ended).toLocaleString()}</p>
          <p>{failureLabel(entry.report)}</p>
        </summary>
        <FailureReport report={entry.report} />
      </details>
    {:else}
      <p>{t("暂无崩溃报告")}</p>
    {/each}
  </section>
</Subpage>

<style>
  h2 { margin: 0; font-size: 16px; }
  .row { display: flex; align-items: center; justify-content: space-between; min-height: 46px; gap: 6px; flex-wrap: wrap; font-size: 15px; }
  .row h2 { margin-right: auto; }
  p { margin: 4px 0 0; color: var(--fg2); font-size: 13px; line-height: 1.6; overflow-wrap: anywhere; }
  .scope { margin-top: 14px; border-top: 1px solid var(--line); padding-top: 12px; }
  details { padding-bottom: 12px; }
  summary { cursor: pointer; padding: 12px 0; overflow-wrap: anywhere; font-size: 15px; font-weight: 500; }
  summary p { font-weight: 400; }
</style>
