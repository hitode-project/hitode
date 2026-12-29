<script lang="ts">
  import { onMount } from "svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { expand } from "../lib/transitions";
  import { call } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { network, networkError } from "../lib/network.svelte";
  import { assessment, sharedActions, type Catalog } from "../lib/sharing";
  import { storageSize } from "../lib/storage";
  import { transfer } from "../lib/transfer.svelte";

  let { peer, name, initial = false }: { peer: string; name: string; initial?: boolean } = $props();
  let trigger: HTMLButtonElement;
  onMount(() => {
    if (!initial) return;
    open = true;
    void load(0);
    requestAnimationFrame(() => revealControl(trigger));
  });
  let open = $state(false);
  let loading = $state(false);
  let page = $state<Catalog>({ games: [], next: null });
  let cursor = $state(0);
  let previous = $state<number[]>([]);
  let problem = $state("");
  let release = $state("");
  const active = $derived(transfer.current?.peer === peer ? transfer.current : null);
  const progress = $derived(transfer.progress);
  const busy = $derived(!!transfer.current || loading);
  const copies = $derived(network.games.filter(g => g.peer === peer && g.gameId));
  const entries = $derived([...page.games].sort((a, b) => Number(b.offered) - Number(a.offered)));

  async function load(at: number, back = false) {
    if (loading) return;
    loading = true;
    problem = "";
    release = "";
    try {
      const [catalog] = await Promise.all([
        call<Catalog>("library_catalog", { peer, cursor: at }, { games: [], next: null }),
        network.loadGames(),
      ]);
      page = catalog;
      if (back) previous.pop();
      else if (at === 0) previous = [];
      else if (at !== cursor) previous.push(cursor);
      cursor = at;
    } catch (e) {
      problem = String(e) === "network_unsupported" ? t("请在电脑上更新 Hitode 并开启游戏共享。") : networkError(e);
    } finally {
      loading = false;
    }
  }
</script>

<div class="shared">
  <button class="quiet" bind:this={trigger} aria-expanded={open}
    onclick={() => { open = !open; if (open) void load(0); }}>
    {t("浏览 {0} 的游戏库", name)} {open ? "▴" : "▾"}
  </button>
  {#if active}
    <div class="activity" role="status">
      <strong>{active.title}</strong>
      {#if progress?.total}
        <progress max={progress.total} value={progress.bytes}></progress>
        <span>{t("正在下载 {0} / {1}", storageSize(progress.bytes), storageSize(progress.total))}</span>
      {:else}
        <progress></progress>
        <span>{t("{0} 个文件", progress?.files ?? 0)}</span>
      {/if}
      {#if active.action !== "confirm" && active.action !== "release"}
        <button class="quiet" disabled={transfer.stopping} onclick={() => transfer.cancel()}>
          {t(active.action === "download" ? "暂停" : "取消")}
        </button>
      {/if}
    </div>
  {/if}
  {#if transfer.problem?.peer === peer}
    <p role="alert">{transfer.problem.message}</p>
  {/if}
  {#if open}
    <div class="toolbar">
      <p>{t("仅添加来自可信电脑的游戏。存档由配对同步单独处理。")}</p>
      <button class="quiet" disabled={busy} onclick={() => load(0)}>{t("刷新")}</button>
    </div>
    {#if loading}<progress></progress>
    {:else if problem}<p role="alert">{problem}</p>
    {:else}
      <div class="items" transition:expand>
        {#each entries as item (item.share)}
          {@const copy = copies.find(g => g.share === item.share)}
          {@const localExe = copy?.gameId ? library.get(copy.gameId)?.exe : undefined}
          {@const actions = sharedActions(item, copy, localExe)}
          <div class="entry">
            <div class="title">
              <strong>{item.title}</strong>
              {#if item.offered}<p class="offer">{t("电脑已发送，等待接收")}</p>{/if}
              <p>{item.available ? t(assessment(item.readiness)) : t("暂不可用")}
                {item.access === "browse" ? " · " + t("仅浏览") : ""}
                {item.readiness.machine ? " · " + item.readiness.machine : ""}
                {item.readiness.codepage ? " · CP" + item.readiness.codepage : ""}
                {item.readiness.disc ? " · " + t("光盘") : ""}
                {item.readiness.registry ? " · .reg" : ""}
              </p>
              {#if copy}
                <p>{copy.offline ? t("已全部下载，可离线游玩") : t("已下载 {0} / {1}", storageSize(copy.cached), storageSize(copy.total))}</p>
              {/if}
              {#if actions.renamed && localExe}
                <p>{t("主程序名称不同。请在电脑上重新选择「{0}」作为主程序后刷新，再更新副本。", localExe)}</p>
              {/if}
            </div>
            <div class="actions">
              {#if actions.add}
                <button class="secondary" disabled={busy} onclick={() => transfer.run(peer, item, "add")}>{t("添加并按需读取")}</button>
              {/if}
              {#if actions.download}
                <button class="secondary" disabled={busy} onclick={() => transfer.run(peer, item, "download")}>
                  {t(copy?.kept ? "继续下载" : item.offered ? "接收并下载" : "离线下载")}
                </button>
              {:else if actions.confirm}
                <button class="quiet" disabled={busy} onclick={() => transfer.run(peer, item, "confirm")}>{t("确认已接收")}</button>
              {/if}
              {#if copy?.gameId}
                {@const gameId = copy.gameId}
                {#if actions.ready}
                  <button class="primary" disabled={busy} onclick={() => nav.go({ name: "launch", gameId })}>{t("开始游戏")}</button>
                {/if}
                <button class="quiet" disabled={busy} onclick={() => nav.go({ name: "game-saves", gameId })}>{t("管理存档")}</button>
                {#if actions.update}
                  <button class="secondary" disabled={busy} onclick={() => transfer.run(peer, item, "update")}>
                    {t(copy.updating ? "重试更新" : "更新到电脑上的版本")}
                  </button>
                {:else if actions.release}
                  {#if release === copy.id}
                    <p>{t("更新前需释放离线副本。存档和本地修改会保留。")}</p>
                    <button class="quiet" disabled={busy} onclick={() => (release = "")}>{t("取消")}</button>
                    <button class="secondary" disabled={busy} onclick={() => transfer.run(peer, item, "release")}>{t("释放空间")}</button>
                  {:else}
                    <button class="quiet" disabled={busy} onclick={() => (release = copy.id)}>{t("电脑上有新版本")}</button>
                  {/if}
                {/if}
              {/if}
            </div>
          </div>
        {:else}
          <p>{t("这台电脑还没有共享游戏。")}</p>
        {/each}
      </div>
      <div class="actions">
        {#if previous.length}
          <button class="quiet" disabled={busy} onclick={() => load(previous.at(-1)!, true)}>{t("上一页")}</button>
        {/if}
        {#if page.next != null}
          <button class="quiet" disabled={busy} onclick={() => load(page.next!)}>{t("下一页")}</button>
        {/if}
      </div>
    {/if}
  {/if}
</div>
<style>
  .shared { padding: 0 0 12px; }
  .shared p { font-size: 12.5px; line-height: 1.5; color: var(--fg3); margin: 4px 0; }
  .shared .offer { color: var(--accent); }
  .shared [role="alert"] { color: var(--danger); }
  .items { max-height: min(56vh, 580px); overflow: auto; }
  .activity, .toolbar, .entry, .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; }
  .toolbar, .entry { padding: 12px 0; border-bottom: 1px solid var(--line); }
  .title, .toolbar p { flex: 1 1 165px; min-width: 0; }
  .title, .activity { font-size: 14px; overflow-wrap: anywhere; }
  .activity { padding: 8px 0; }
  progress { accent-color: var(--accent); width: 100%; height: 6px; }
  .shared button { min-height: 44px; white-space: normal; overflow-wrap: anywhere; }
</style>
