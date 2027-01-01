<script lang="ts">
  import { onMount, tick } from "svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { pickPortableFile, previewPortableFile, type PortableFilePreview, type PortableSyncResult } from "../lib/save-sync.svelte";
  import { exportLibrary, importLibrary, portableSync, syncPortable, togglePortable } from "../lib/portable-sync.svelte";
  import CloudPanel from "./CloudPanel.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import UnlinkedMatchPanel from "./UnlinkedMatchPanel.svelte";

  let { busy = $bindable() }: { busy: boolean } = $props();
  let status = $state("");
  let error = $state("");
  let preview = $state.raw<{ path: string; view: PortableFilePreview }>();
  let opener = $state<HTMLButtonElement>();

  async function run(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    error = status = "";
    try {
      await work();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  function report(result?: PortableSyncResult, fromFile = false) {
    if (!result) return;
    error = result.errors.join("\n");
    if (result.addedGames || result.updatedGames) {
      status = t("已新增 {0} 个游戏，更新 {1} 个游戏", result.addedGames, result.updatedGames);
    } else if (result.olderPeers.length) {
      status = t("「{0}」版本过旧，更新后可同步游戏库", result.olderPeers.join(", "));
    } else if (!error) {
      status = fromFile || result.reachableSources ? t("已是最新") : t("未连接到在线设备或云同步");
    }
  }

  function pick() {
    return run(async () => {
      const path = await pickPortableFile();
      if (path) preview = { path, view: await previewPortableFile(path) };
    });
  }

  async function close() {
    preview = undefined;
    await tick();
    revealControl(opener);
  }

  async function restore(path: string) {
    await run(async () => {
      report(await importLibrary(path), true);
      preview = undefined;
    });
    if (!preview) await close();
  }

  onMount(() => {
    if (nav.visit.importLibrary) {
      delete nav.visit.importLibrary;
      void pick();
    }
  });
</script>

<section class="sec" aria-labelledby="portable-title">
  <div class="heading">
    <h2 id="portable-title">{t("同步游戏库与通用配置")}</h2>
    <SettingsSwitch touch={device.touch} label={t("同步游戏库与通用配置")} checked={portableSync.enabled}
      disabled={busy || !portableSync.ready} onchange={v => run(() => togglePortable(v))} />
  </div>
  <div class="toolbar">
    <button class="secondary" disabled={busy || !portableSync.enabled}
      onclick={() => run(async () => report(await syncPortable()))}>{t("立即同步库与配置")}</button>
    <button class="quiet" disabled={busy} onclick={() => run(async () => {
      const file = await exportLibrary();
      if (file) status = t("已导出 {0}", file.label);
    })}>{t("导出游戏库与配置…")}</button>
    <button class="quiet" bind:this={opener} disabled={busy || !!preview} onclick={pick}>{t("导入游戏库与配置…")}</button>
  </div>
  {#if preview}
    {@const { path, view } = preview}
    <CloudPanel title={t("导入游戏库与配置…")} focus="button" {busy} {error} notice="" done={false} onclose={close}>
      <p>{t("{0} 个游戏（新增 {1} 个，已有 {2} 个）", view.gameCount, view.newGameCount, view.existingGameCount)}</p>
      <p>{t("{0} 张封面 · {1} 项配置", view.coverCount, view.settingsCount)}
        {#if view.hasSubtitles} · {t("含字幕设置")}{/if}</p>
      {#snippet actions()}
        <button class="primary" disabled={busy} onclick={() => restore(path)}>{t("确认导入")}</button>
      {/snippet}
    </CloudPanel>
  {:else if error}
    <p role="alert">{error}</p>
  {/if}
  {#if status}<p role="status">{status}</p>{/if}
  <UnlinkedMatchPanel bind:busy />
</section>

<style>
  section { display: grid; gap: 10px; }
  .toolbar, .heading { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; justify-content: space-between; }
  .toolbar { justify-content: flex-start; }
  h2 { margin: 0; font-size: var(--text-body); font-weight: 500; }
  p { margin: 0; color: var(--fg2); font-size: var(--text-body); line-height: 1.5; overflow-wrap: anywhere; white-space: pre-line; }
  [role="alert"] { color: var(--danger); }
  button { white-space: normal; max-width: 100%; }
</style>
