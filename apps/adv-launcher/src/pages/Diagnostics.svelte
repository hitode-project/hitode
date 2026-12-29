<script lang="ts">
  import Icon from "../components/Icon.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { debugging } from "../lib/prefs.svelte";

  const touch = $derived(device.phone || device.touch);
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
    <h2>{t("报告记录")}</h2>
    <button class="row reports" onclick={() => nav.go({ name: "reports" })}>
      {t("查看崩溃报告与匿名报告")} <Icon name="chevron-right" />
    </button>
  </section>
</Subpage>

<style>
  h2 { margin: 0; font-size: 16px; }
  .row { display: flex; align-items: center; justify-content: space-between; min-height: var(--row-height); gap: 6px; flex-wrap: wrap; font-size: var(--row-size); }
  .reports { width: 100%; background: none; color: var(--fg); padding: 0; border: none; cursor: pointer; }
  .reports:hover { color: var(--accent); }
  p { margin: 4px 0 0; color: var(--fg2); font-size: 13px; line-height: 1.6; overflow-wrap: anywhere; }
  .scope { margin-top: 14px; border-top: 1px solid var(--line); padding-top: 12px; }
</style>
