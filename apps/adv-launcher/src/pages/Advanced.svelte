<script lang="ts">
  import Icon from "../components/Icon.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { Tuning } from "../lib/report";
  import { setPref } from "../lib/settings-form.svelte";

  type Flag = Exclude<keyof Tuning, "codec" | "row_workers">;
  const tuning = $derived(prefs.tuning);
  const touch = $derived(device.phone || device.touch);

  function change(key: keyof Tuning, value: Tuning[keyof Tuning]) {
    const next = { ...tuning, [key]: value };
    if (value === false || value === null || value === "native") delete next[key];
    setPref("tuning", next);
  }
</script>

{#snippet toggle(key: Flag, label: string, enabled = true)}
  <div class="row">
    {label}
    <SettingsSwitch {label} {touch} checked={enabled !== !!tuning[key]} onchange={(v) => change(key, v !== enabled)} />
  </div>
{/snippet}

<Subpage title={t("高级设置")} grouped>
  <div class="row toolbar">
    <div class="notice">
      <Icon name="warning" size={20} />
      <div>
        <strong>{t("除非你知道自己在做什么，否则不建议调整这些设置。")}</strong>
        {t("对所有游戏生效，下次启动时应用。")}
      </div>
    </div>
    <button class="secondary" disabled={!Object.keys(tuning).length} onclick={() => setPref("tuning", {})}>{t("恢复默认")}</button>
  </div>
  <section class="sec">
    <h2>{t("执行方式")}</h2>
    {@render toggle("interpreter", t("使用解释器（较慢）"), false)}
    {#if !tuning.interpreter}
      {@render toggle("speed", t("优先优化运行速度"), false)}
      {@render toggle("no_code_cache", t("JIT 代码缓存"))}
      {@render toggle("no_tiering", t("分层编译"))}
      {@render toggle("no_region_linking", t("代码区域链接"))}
      {@render toggle("sync_compilation", t("异步编译"))}
    {/if}
  </section>
  <div class="section-stack">
    <section class="sec">
      <h2>{t("兼容性")}</h2>
      {@render toggle("no_time_skip", t("启动与快进时跳过等待"))}
      {@render toggle("d3d9_sm3", "Direct3D 9 · Shader Model 3", false)}
      {@render toggle("no_audio", t("音频输出"))}
      <div class="row">
        {t("编解码")}
        <SettingsSeg label={t("编解码")} variant={touch ? "phone" : "page"}
          options={[{ value: "native", label: t("原生") }, { value: "guest", label: t("游戏") }, { value: "verify", label: t("校验") }]}
          value={tuning.codec ?? "native"} onpick={(v) => change("codec", v)} />
      </div>
    </section>
    <section class="sec">
      <h2>{t("图像处理")}</h2>
      {@render toggle("no_row_batching", t("批量处理图像行"))}
      {#if !tuning.no_row_batching}
        <label class="row">
          {t("辅助线程数")}
          <span class="select-face">
            <select value={tuning.row_workers ?? ""} onchange={(e) => change("row_workers", e.currentTarget.value === "" ? null : Number(e.currentTarget.value))}>
              <option value="">{t("自动")}</option>
              {#each Array(65) as _, n}<option value={n}>{n}</option>{/each}
            </select>
            <Icon name="chevron-down" size={12} stroke={1.6} />
          </span>
        </label>
      {/if}
    </section>
  </div>
</Subpage>

<style>
  h2 { margin: 0 0 8px; font-size: 16px; }
  .row { display: flex; align-items: center; justify-content: space-between; gap: 8px; min-height: 48px; font-size: 15px; flex-wrap: wrap; }
  .toolbar { color: var(--fg2); font-size: 14px; }
  .notice { display: flex; gap: 10px; line-height: 1.6; }
  .notice :global(svg) { flex: none; color: #d58610; margin-top: 2px; }
  strong { display: block; color: var(--fg); font-size: 15px; font-weight: 600; }
  .toolbar button { margin-left: auto; }
  select { font: inherit; color: var(--fg); background: var(--field); border: 1px solid var(--line); padding: 6px 12px; border-radius: 10px; }
</style>
