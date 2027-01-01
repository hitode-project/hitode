<script lang="ts">
  import { onDestroy } from "svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { inTauri } from "../lib/bridge";
  import { failures } from "../lib/failures.svelte";
  import { libraryInspect, pickComponentFile } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import type { LaunchProblem } from "../lib/launch-problem";
  import { runs } from "../lib/launch.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { openIssueTemplate, type ReportForm } from "../lib/report-form.svelte";
  import { COMPONENT_SOURCES, type ComponentId } from "../lib/redist";
  import { runtimeInstall } from "../lib/runtime-install.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { recoverPendingTransaction } from "../lib/saves.svelte";
  import ComponentProgress from "./ComponentProgress.svelte";
  import Icon from "./Icon.svelte";

  let { gameId, problem, form, recovering = $bindable(false) }: {
    gameId: string;
    problem: LaunchProblem;
    form?: ReportForm;
    recovering?: boolean;
  } = $props();
  const recovery = $derived(problem.recovery);
  const busy = $derived(form?.sending || recovering);
  const retryOnly = $derived(!form && !recovery && problem.situation === "crash");
  const installing = $derived(typeof recovery === "object" && recovering && runtimeInstall.step !== null);
  let registryFile = $state("");
  let error = $state("");
  let active = true;
  onDestroy(() => {
    active = false;
    // Nothing would show a download that went on.
    if (installing) runtimeInstall.cancel();
  });

  // The registry hint is optional. It must not delay the form or navigate on completion.
  $effect(() => {
    const game = library.get(gameId);
    if (recovery !== "registry" || !inTauri || !game || game.setup) return;
    let live = true;
    libraryInspect(game.path).then((found) => {
      if (live) registryFile = found?.registryFiles?.[0] ?? "";
    }).catch(() => {});
    return () => { live = false; };
  });

  /** Starts again what failed, which need not be the game's main program. */
  function retry(skipSync = false) {
    const { exe } = problem;
    if (exe && /\.(bat|cmd)$/i.test(exe)) {
      // A script runs behind the run page, which opened this one.
      nav.back();
      runs.runScript(gameId, exe);
      return;
    }
    nav.replace({ name: "launch", gameId, skipSync, ...(exe ? { exe } : {}) });
  }

  async function repair(action: () => Promise<unknown>) {
    if (busy) return;
    error = "";
    recovering = true;
    try {
      const result = await action();
      if (active && result !== false) retry();
    } catch (e) {
      error = String(e);
    } finally {
      recovering = false;
    }
  }

  async function relocate() {
    const recovered = await library.relocate(gameId);
    if (!recovered && library.relocateError?.id === gameId) error = library.relocateError.message;
    return recovered;
  }

  async function importComponent(id: ComponentId) {
    const path = await pickComponentFile();
    if (!path || !active) return false;
    return runtimeInstall.install(id, path);
  }
</script>

{#snippet retryButton()}
  <button class="quiet retry" disabled={busy} onclick={() => retry()}>
    <Icon name="refresh" />{t("再试一次")}
  </button>
{/snippet}

<div class="recovery" class:embedded={!!form}>
  <div class="summary">
    <div class="reason"><Icon name="warning" size={17} /><strong>{problem.reason}</strong></div>
    {#if retryOnly}{@render retryButton()}{/if}
  </div>
  {#if typeof recovery === "object"}
    <small>{t(COMPONENT_SOURCES[recovery.id])}</small>
  {:else if recovery === "sync-error"}
    <small>{t("云同步异常，仍可使用本机存档启动。")}</small>
  {:else if recovery === "save-tx"}
    <small>{t("原存档已安全备份，恢复后即可继续。")}</small>
  {:else if registryFile}
    <small>{t("目录中发现 {0}，首次运行前可能需要先执行。", registryFile)}</small>
  {/if}
  {#if form?.loadError}
    <small role="alert">{t("读不到游戏程序，暂时无法生成报告。")}</small>
  {:else if form && !form.context}
    <small role="status">{t("正在整理诊断信息…")}</small>
  {:else if form?.crashEnded}
    <small>{t(failures.stored ? "诊断报告已保存在本机" : "报告仅在本次打开期间可用，请立即导出")}</small>
  {/if}
  {#if error}<small role="alert">{error}</small>{/if}
  {#if installing}<ComponentProgress />{/if}
  <div class="actions">
    {#if installing}
      <button class="secondary" disabled={runtimeInstall.step?.stage === "install"} onclick={() => runtimeInstall.cancel()}>{t("取消下载")}</button>
    {:else if typeof recovery === "object"}
      {@const id = recovery.id}
      <button class="secondary" disabled={busy} onclick={() => repair(() => runtimeInstall.install(id))}>{t("安装并启动")}</button>
      <button class="secondary" disabled={busy} onclick={() => repair(() => importComponent(id))}>{t("从本地导入…")}</button>
    {:else if recovery === "permission"}
      <button class="secondary" disabled={busy} onclick={() => repair(() => androidStorage.request())}>{t("去授权")}</button>
    {:else if recovery === "missing" || recovery === "access"}
      <button class="secondary" disabled={busy} onclick={() => repair(relocate)}>{t(recovery === "missing" ? "重新定位…" : "重新选择文件夹…")}</button>
    {:else if recovery === "save-tx"}
      <button class="secondary" disabled={busy} onclick={() => repair(() => recoverPendingTransaction(gameId, "rollback"))}>{t("回滚原存档")}</button>
      <button class="secondary" disabled={busy} onclick={() => repair(() => recoverPendingTransaction(gameId, "retry"))}>{t("继续完成")}</button>
      <button class="quiet" disabled={busy} onclick={() => nav.replace({ name: "game-saves", gameId })}>{t("存档…")}</button>
    {:else if recovery === "save-conflict"}
      <button class="secondary" disabled={busy} onclick={() => nav.replace({ name: "game-saves", gameId })}>{t("存档…")}</button>
    {:else if recovery === "sync-error"}
      <button class="secondary" disabled={busy} onclick={() => retry(true)}>{t("使用本机存档启动")}</button>
      <button class="quiet" disabled={busy} onclick={() => nav.replace({ name: "save-sync" })}>{t("存档与同步设置…")}</button>
    {:else if registryFile}
      <button class="secondary" disabled={busy} onclick={() => nav.replace({ name: "game-run", gameId })}>{t("脚本与注册表…")}</button>
    {/if}
    {#if problem.situation === "save" && (cloudSync.enabled || recovery === "sync-error")}
      <button class="quiet" disabled={busy}
        onclick={() => nav.replace({ name: "save-sync" }, { browseCloud: true })}>{t("浏览云端存档（解密导出 ZIP）…")}</button>
    {/if}
    {#if !form && !retryOnly && !installing && recovery !== "save-tx"}{@render retryButton()}{/if}
    {#if problem.situation === "no_start" && !installing}
      <button class="quiet" disabled={busy} onclick={() => nav.replace({ name: "game-settings", gameId })}>{t("此游戏的设置…")}</button>
    {/if}
    {#if form?.loadError}
      <button class="quiet" disabled={busy} onclick={() => openIssueTemplate().catch(() => { error = t("没能打开问题页，请再试一次"); })}>
        GitHub Issue
      </button>
    {/if}
  </div>
  <div class="choices">
    <button class={form ? "secondary" : "primary"} disabled={form?.sending} onclick={() => nav.home()}>
      <Icon name="grid" size={18} />{t("返回游戏库")}
    </button>
    {#if !form}
      <button class="secondary" disabled={busy} onclick={() => nav.replace({ name: "report", gameId, problem })}>
        <Icon name="file" size={18} />{t("报告问题")}
      </button>
    {:else if recovery !== "save-tx"}
      <button class="secondary" disabled={busy} onclick={() => retry()}>
        <Icon name="refresh" size={18} />{t("再试一次")}
      </button>
    {/if}
  </div>
</div>

<style>
  .recovery {
    display: grid;
    gap: var(--label-gap);
    overflow-wrap: anywhere;
  }
  .embedded { padding-bottom: var(--form-gap); border-bottom: 1px solid var(--line); }
  .recovery:not(.embedded) { gap: var(--form-gap); }
  .summary { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--inline-gap); }
  .retry { display: inline-flex; align-items: center; gap: var(--label-gap); }
  .reason { display: flex; align-items: flex-start; gap: var(--label-gap); color: var(--fg); font-size: var(--text-lead); }
  .reason :global(svg) { flex: none; color: var(--accent); }
  small { font-size: var(--text-caption); color: var(--fg3); line-height: 1.5; }
  small[role="alert"] { color: var(--danger); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--label-gap); margin-top: var(--nav-inset); }
  button { box-sizing: border-box; min-height: var(--control-height); font-size: var(--text-body); border-radius: var(--radius-control); }
  .actions:not(:has(> button)) { display: none; }
  .actions:has(> button:nth-child(4)) {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
  .actions button { height: auto; justify-content: center; text-align: center; }
  .actions .secondary { padding: var(--label-gap) var(--control-padding); }
  .choices { display: flex; flex-wrap: wrap; gap: var(--form-gap); margin-top: var(--nav-inset); }
  .choices button {
    flex: 1 1 7.5em;
    height: auto;
    min-height: calc(var(--control-height) + var(--form-gap));
    padding: var(--inline-gap) var(--control-padding);
    gap: var(--inline-gap);
    font-size: var(--text-heading);
    font-weight: 600;
    line-height: 1.3;
    text-align: center;
    text-wrap: balance;
  }
  .choices button:lang(en), .choices button:lang(ja) { flex-basis: 11em; }
  .choices :global(svg) { flex: none; }
</style>
