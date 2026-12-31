<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { onMount, tick } from "svelte";
  import { libraryPickFolder } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { library, matchUnlinked, applyUnlinkedMatches, type UnlinkedMatch } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import CloudPanel from "./CloudPanel.svelte";

  let { busy = $bindable() }: { busy: boolean } = $props();
  let matches = $state.raw<UnlinkedMatch[]>([]);
  let checked = $state<boolean[]>([]);
  let query = $state("");
  let opener = $state<HTMLButtonElement>();
  let status = $state("");
  let error = $state("");
  const selected = $derived(matches.filter((_, index) => checked[index]));
  const visible = $derived.by(() => {
    const needle = query.trim().toLowerCase();
    return matches
      .map((match, index) => ({ match, index }))
      .filter(({ match }) => !needle ||
        [match.gameTitle, displayWinPath(match.folder), match.exe].some((text) => text.toLowerCase().includes(needle)));
  });
  const allVisibleChecked = $derived(visible.length > 0 && visible.every(({ index }) => checked[index]));
  const available = $derived(library.games.some(game => game.offline === "unlinked"));

  onMount(() => {
    if (nav.visit.matchUnlinked) {
      delete nav.visit.matchUnlinked;
      revealControl(opener);
    }
  });

  async function scan() {
    busy = true;
    error = status = "";
    try {
      const root = await libraryPickFolder();
      if (!root) return;
      status = t("正在扫描…");
      query = "";
      matches = await matchUnlinked(root);
      checked = matches.map(() => true);
      status = matches.length ? "" : t("未找到可关联的游戏。");
    } catch (e) {
      status = "";
      error = String(e);
    } finally {
      busy = false;
    }
  }

  function toggleVisible(next: boolean) {
    const copy = [...checked];
    for (const { index } of visible) copy[index] = next;
    checked = copy;
  }

  async function close() {
    matches = [];
    query = "";
    await tick();
    revealControl(opener);
  }

  async function link() {
    busy = true;
    error = "";
    try {
      const count = await applyUnlinkedMatches(selected.map(({ gameId, folder, exe, codepage }) =>
        ({ gameId, folder, exe, codepage })));
      status = t("已关联 {0} 个游戏", count);
      await close();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

{#if available && !matches.length}
  <div class="toolbar">
    <button class="secondary" bind:this={opener} disabled={busy} onclick={scan}>{t("扫描文件夹并关联游戏…")}</button>
  </div>
{/if}
{#if status}<p role="status">{status}</p>{/if}
{#if matches.length}
  <CloudPanel title={t("扫描文件夹并关联游戏…")} focus="input" {busy} {error} notice="" done={false} onclose={close}>
    <div class="match-head">
      <label class="sel-all">
        <input type="checkbox" checked={allVisibleChecked} disabled={busy || !visible.length}
          onchange={(e) => toggleVisible(e.currentTarget.checked)} />
        <span>{selected.length ? t("已选 {0} 项", selected.length) : t("全选")}</span>
      </label>
      <span class="count tabular">{visible.length} / {matches.length}</span>
    </div>
    {#if matches.length > 8}
      <input class="field" type="search" aria-label={t("搜索游戏")} placeholder={t("搜索游戏")}
        bind:value={query} disabled={busy} />
    {/if}
    <div class="match-list">
      {#each visible as { match, index } (index)}
        <label class="match-row">
          <input type="checkbox" bind:checked={checked[index]} disabled={busy} />
          <span>
            <span class="match-title">{match.gameTitle}</span>
            <span class="match-meta">
              {match.confidence === "fingerprint" ? t("指纹") : match.confidence === "metadata" ? t("资料") : t("标题")}
            </span>
            <bdi>{displayWinPath(match.folder)} · {match.exe}</bdi>
          </span>
        </label>
      {:else}
        <p>{t("没有匹配的游戏")}</p>
      {/each}
    </div>
    {#snippet actions()}
      <button class="primary" disabled={busy || !selected.length} onclick={link}>{t("关联所选游戏（{0}）", selected.length)}</button>
    {/snippet}
  </CloudPanel>
{:else if error}
  <p role="alert">{error}</p>
{/if}

<style>
  .toolbar { display: flex; flex-wrap: wrap; gap: 8px; }
  .match-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; }
  .sel-all { display: inline-flex; align-items: center; gap: 8px; font-size: var(--text-body); cursor: pointer; }
  .count { font-size: var(--text-caption); color: var(--fg3); font-variant-numeric: tabular-nums; }
  .match-list { display: grid; gap: 2px; max-height: 44vh; overflow: auto; overscroll-behavior: contain; padding-inline-end: 4px; }
  .match-row { display: flex; align-items: flex-start; gap: 10px; padding: 8px 0; border-top: 1px solid var(--line); font-size: var(--text-lead); cursor: pointer; }
  .match-row:first-child { border-top: none; }
  .match-row input { flex: 0 0 auto; margin: 3px 0 0; }
  .match-row > span { min-width: 0; display: grid; gap: 2px; }
  .match-title { font-weight: 500; line-height: 1.35; overflow-wrap: anywhere; }
  .match-meta { justify-self: start; padding: 0 var(--inline-gap); background: var(--control-fill); border-radius: var(--radius-pill); font-size: var(--text-caption); color: var(--fg2); line-height: 1.35; }
  bdi { display: block; color: var(--fg3); font-size: var(--text-caption); line-height: 1.35; overflow-wrap: anywhere; }
  button { white-space: normal; max-width: 100%; }
  p { margin: 0; font-size: var(--text-body); overflow-wrap: anywhere; }
  [role="alert"] { color: var(--danger); }
</style>
