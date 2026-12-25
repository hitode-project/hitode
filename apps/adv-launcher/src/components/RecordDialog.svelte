<script lang="ts">
  import { libraryOnly } from "../lib/bridge";
  import { onMount } from "svelte";
  import { workLabel } from "../lib/metadata.svelte";
  import { MediaQuery } from "svelte/reactivity";
  import { fade, scale } from "svelte/transition";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";
  import { bylineLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import Portal from "./Portal.svelte";
  import { saveOverview } from "../lib/saves.svelte";
  import { storageSize } from "../lib/storage";
  import type { Game } from "../lib/types";

  let { record, onclose }: { record: Game; onclose: () => void } = $props();

  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");
  let busy = $state(false);
  let confirmDelete = $state(false);
  let error = $state("");

  const orphan = $derived(saveOverview.orphans.find((o) => o.gameId === record.id) ?? null);
  const reimporting = $derived(library.relocating === record.id);

  onMount(() => {
    if (!libraryOnly) void saveOverview.refresh().catch(() => {});
  });

  function dismiss() {
    if (!busy && !reimporting) onclose();
  }

  $effect(() => nav.onBack(() => { dismiss(); return true; }));

  async function reimport() {
    if (busy || reimporting) return;
    busy = true;
    error = "";
    try {
      const restored = await library.reimportRecord(record.id);
      if (restored) {
        onclose();
        library.focus = restored.id;
        nav.home("all");
      }
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function removeRecord() {
    if (busy || reimporting) return;
    busy = true;
    error = "";
    try {
      await library.deleteRecord(record.id);
      onclose();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  function openSaves() {
    onclose();
    nav.go({ name: "save-storage" });
  }
</script>

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      dismiss();
    }
  }}
/>

<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" aria-label={t("关闭")} onclick={dismiss} transition:fade={{ duration: reduced.current ? 0 : 160 }}></button>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="record-dialog-heading" transition:scale={{ start: 0.96, duration: reduced.current ? 0 : 180 }}>
    <header class="head">
      <h2 id="record-dialog-heading">{t("游玩记录")}</h2>
      <button type="button" class="icon-btn" aria-label={t("关闭")} disabled={busy || reimporting} onclick={dismiss}>
        <Icon name="close" stroke={1.5} />
      </button>
    </header>

    <div class="body">
      <div class="hero">
        <Cover game={record} style="width: 84px; flex: 0 0 auto; border-radius: 6px; box-shadow: 0 8px 20px rgba(0, 0, 0, 0.16), 0 0 0 1px var(--line)">
          {#snippet children({ hidden })}
            {#if hidden}
              <button type="button" class="reveal" onclick={() => (library.revealed[record.id] = true)} aria-label={t("显示封面")}>
                <Icon name="eye" size={14} stroke={1.5} />
              </button>
            {/if}
          {/snippet}
        </Cover>
        <div class="titles">
          <h3 lang="ja">{record.title}</h3>
          {#if bylineLabel(record.brand, record.year)}
            <div class="byline" lang="ja">{bylineLabel(record.brand, record.year)}</div>
          {/if}
        </div>
      </div>

      <dl class="meta">
        <dt>{t("累计时长")}</dt><dd class="tabular">{playTimeLabel(record.playMinutes)}</dd>
        <dt>{t("上次游玩")}</dt><dd>{lastPlayedLabel(record.lastPlayed, library.now)}</dd>
        {#if record.vndb}
          <dt>{t("游戏资料")}</dt><dd>{workLabel(record.vndb.id)}</dd>
        {/if}
        {#if orphan}
          <dt>{t("存档")}</dt>
          <dd>
            <button type="button" class="link-btn tabular" onclick={openSaves}>
              {t("{0} 个存档集 · {1}", orphan.setCount, storageSize(orphan.bytes))} ›
            </button>
          </dd>
        {/if}
      </dl>

      {#if error}<p class="error" role="alert">{error}</p>{/if}
    </div>

    <footer class="actions">
      {#if confirmDelete}
        <span class="confirm-text">{t("删除此游玩记录？")}</span>
        <div class="right">
          <button type="button" class="quiet" disabled={busy} onclick={() => (confirmDelete = false)}>{t("取消")}</button>
          <button type="button" class="primary destructive" disabled={busy} onclick={() => void removeRecord()}>{t("删除")}</button>
        </div>
      {:else}
        <button type="button" class="quiet danger-text" disabled={busy || reimporting} onclick={() => (confirmDelete = true)}>
          {t("删除记录")}
        </button>
        <div class="right">
          <button type="button" class="primary" disabled={busy || reimporting} onclick={() => void reimport()}>
            {reimporting && library.relocateStatus ? library.relocateStatus : t("重新导入…")}
          </button>
        </div>
      {/if}
    </footer>
  </div>
</div>
</Portal>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: grid;
    place-items: center;
    padding: 20px;
  }
  .scrim {
    all: unset;
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.42);
    animation: fade 0.16s ease;
  }
  .dialog {
    position: relative;
    width: min(440px, calc(100vw - 32px));
    background: var(--pop);
    color: var(--fg);
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08);
    overflow: hidden;
    animation: pop 0.18s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 18px 14px 14px 22px;
    border-bottom: 1px solid var(--line);
  }
  h2 {
    margin: 0;
    font-size: 16px;
    line-height: 1.35;
    font-weight: 600;
  }
  .body {
    padding: 20px 22px;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }
  .hero {
    display: flex;
    align-items: flex-start;
    gap: 16px;
  }
  .titles {
    min-width: 0;
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding-top: 2px;
  }
  h3 {
    margin: 0;
    font-size: 16px;
    line-height: 1.35;
    font-weight: 600;
    word-break: break-word;
  }
  .byline {
    font-size: 12.5px;
    color: var(--fg3);
  }
  .reveal {
    all: unset;
    position: absolute;
    inset: 0;
    display: grid;
    place-items: center;
    background: rgba(0, 0, 0, 0.28);
    color: #ffffff;
    cursor: pointer;
  }
  .meta {
    margin: 0;
    padding-top: 14px;
    border-top: 1px solid var(--line);
    display: grid;
    grid-template-columns: auto 1fr;
    row-gap: 10px;
    column-gap: 16px;
    font-size: 13px;
  }
  dt {
    color: var(--fg3);
  }
  dd {
    margin: 0;
    text-align: right;
    color: var(--fg);
  }
  .tabular {
    font-variant-numeric: tabular-nums;
  }
  .link-btn {
    all: unset;
    display: inline-flex;
    align-items: center;
    margin: -3px -6px;
    padding: 3px 6px;
    border-radius: 6px;
    font-size: inherit;
    color: var(--fg2);
    cursor: pointer;
  }
  .link-btn:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .link-btn:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .error {
    margin: 0;
    padding: 8px 12px;
    border-radius: 9px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .actions {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 12px 22px 18px;
    border-top: 1px solid var(--line);
  }
  .right {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-left: auto;
  }
  .confirm-text {
    font-size: 13px;
    color: var(--fg2);
  }
  .actions .quiet {
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    display: inline-flex;
    align-items: center;
  }
  .actions .primary {
    height: 36px;
    padding: 0 18px;
    border-radius: 18px;
  }
  .danger-text {
    color: var(--danger);
  }
  .destructive {
    background: var(--danger);
    color: #ffffff;
  }
  :global(:root[data-theme="dark"]) .destructive {
    color: var(--bg);
  }
  @keyframes fade {
    from { opacity: 0; }
    to { opacity: 1; }
  }
  @keyframes pop {
    from { opacity: 0; transform: translateY(6px) scale(0.98); }
    to { opacity: 1; transform: none; }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .dialog {
      animation: none;
    }
  }
</style>
