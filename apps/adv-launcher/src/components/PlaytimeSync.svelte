<script lang="ts">
  import { untrack } from "svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { playtimePreference, playtimeTracking, type PlaytimePreference } from "../lib/play-sync.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { retryTracking, setPref } from "../lib/settings-form.svelte";
  import type { Game } from "../lib/types";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let { game, disabled = false, inSaves = false, onminutes }: {
    game?: Game;
    disabled?: boolean;
    inSaves?: boolean;
    onminutes?: (minutes: number) => void;
  } = $props();
  const switchId = $props.id();
  let preference = $state<PlaytimePreference>();
  let busy = $state(false);
  let error = $state("");
  let retryValue = $state<boolean>();
  let request = 0;
  const label = $derived(t(game ? "随存档同步游玩时长" : "同步并合计游玩时长"));
  const tracking = $derived(prefs.trackPlayTime && playtimeTracking.applied === true);
  const active = $derived(!!preference?.global && preference.enabled && tracking);
  const blocked = $derived(!tracking || (!!game && !preference?.global));
  const trackingFailed = $derived(playtimeTracking.failedTarget !== undefined);
  const showTrackingError = $derived(trackingFailed && nav.route.name !== "settings");

  async function update(next?: boolean) {
    const serial = ++request;
    busy = true;
    error = "";
    try {
      const result = await playtimePreference(game, next);
      if (request !== serial) return;
      preference = result;
      onminutes?.(preference.minutes);
      if (next !== undefined) await library.refresh();
    } catch (e) {
      if (request !== serial) return;
      retryValue = next;
      if (e === "sync-state") preference = undefined;
      error = e === "sync-state" ? "无法读取同步设置，已暂停时长同步。" : "无法更新时长同步设置。";
    } finally {
      if (request === serial) busy = false;
    }
  }
  $effect(() => {
    if (playtimeTracking.applied === undefined && !trackingFailed) return;
    untrack(() => {
      preference = undefined;
      void update();
    });
  });
</script>

<div class="playtime" aria-busy={busy}>
  <fieldset disabled={busy || disabled || !preference || blocked}>
    <label for={switchId}>{label}</label>
    <SettingsSwitch id={switchId} {label} checked={active} touch={device.touch} onchange={update} />
  </fieldset>
  {#if game || showTrackingError || error || !preference || !tracking}
    <div class="note" aria-live="polite">
      {#if game && preference}
        <span class="time">{t("本机 {0} 分钟", preference.minutes)}</span>
        {#if active && preference.linked}
          <span class="time total"> · {t("所有设备共 {0} 分钟", preference.total)}</span>
        {/if}
      {/if}
      {#if showTrackingError}
        <div class="danger">{t("未能保存游玩时间记录设置。")}
          <button class="link" disabled={busy || disabled} onclick={retryTracking}>{t("重试")}</button>
        </div>
      {:else if error}
        <div class="danger">{t(error)}
          <button class="link" disabled={busy || disabled} onclick={() => update(retryValue)}>{t("重试")}</button>
        </div>
      {:else if !preference || playtimeTracking.applied !== prefs.trackPlayTime}
        {t("正在读取同步设置…")}
      {:else if !prefs.trackPlayTime}
        <div>{t("请先在设置中开启记录游玩时间。")}
          <button class="link" disabled={disabled} onclick={() => setPref("trackPlayTime", true)}>{t("开启")}</button>
        </div>
      {:else if game && !preference.global}
        <div>{t("游玩时长同步已在本机关闭。")}
          <button class="link" onclick={() => nav.go({ name: "save-sync" })}>{t("存档与同步设置…")}</button>
        </div>
      {:else if game}
        {#if active && !preference.linked}
          <div>{t("关联作品或设置跨设备作品标识后，将随存档同步。")}</div>
        {/if}
        {#if !inSaves}
          <button class="link" onclick={() => nav.go({ name: "game-saves", gameId: game.id }, { focusSync: true })}>{t("跨设备同步")}</button>
        {/if}
      {/if}
    </div>
  {/if}
</div>

<style>
  .playtime { padding: 6px 0 12px; min-width: 0; }
  fieldset {
    margin: 0;
    border: 0;
    padding: 0;
    min-width: 0;
    min-height: 44px;
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    font-size: 14px;
    color: var(--fg);
  }
  label { flex: 1; padding: 12px 0; cursor: pointer; }
  fieldset:disabled { opacity: .6; }
  fieldset:disabled label { cursor: default; }
  .note { font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); overflow-wrap: anywhere; }
  .time { font-variant-numeric: tabular-nums; }
  .total { color: var(--accent); }
  .danger { color: var(--danger); }
  .link { color: var(--accent); font-size: inherit; padding: 4px 6px; }
  :global([data-device="phone"]) fieldset { font-size: 15px; }
</style>
