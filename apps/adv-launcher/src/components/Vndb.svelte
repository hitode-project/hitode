<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { slide } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import AdultGap from "./AdultGap.svelte";
  import CoverEditor from "./CoverEditor.svelte";
  import { prepareCover, type CoverDraft } from "../lib/cover-art";
  import Icon from "./Icon.svelte";
  import { call, inTauri } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { MetadataSearch, explainMetadata, type Candidates, metadataSources, sourceOf, workLabel, workTitles, workUrl, type MetadataSource } from "../lib/metadata.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import Portal from "./Portal.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { LibraryGame, Novel } from "../lib/host";
  import type { Game } from "../lib/types";

  let { game, onclose, initial, onapplied }: { game: Game; onclose: () => void; initial?: Candidates | undefined; onapplied?: () => void } = $props();
  const candidates = untrack(() => initial);
  let editing = $state(false);
  // Undefined keeps an existing override. Explicitly choosing the default clears it.
  let draft = $state.raw<CoverDraft | null | undefined>();
  let searchInput = $state<HTMLInputElement>();
  onMount(() => { if (!candidates) searchInput?.focus({ preventScroll: true }); });

  let query = $state(untrack(() => game.vndb?.title || game.title));
  let title = $state(untrack(() => game.title));
  let selected = $state<Novel | null>(untrack(() => game.vndb ?? null));
  const lookup = new MetadataSearch(untrack(() => game.vndb ? sourceOf(game.vndb.id) : prefs.metadataSource), candidates, untrack(() => query));
  const results = $derived(lookup.results);
  let saving = $state(false);
  const busy = $derived(lookup.busy || saving);

  /** A search first lists its best few; after a pick only the choice stays. */
  const FIRST = 5;
  let expanded = $state(false);
  let collapsed = $state(false);
  const shown = $derived(
    collapsed && selected
      ? results.filter((vn) => vn.id === selected!.id)
      : expanded
        ? results
        : results.slice(0, FIRST),
  );

  function dismiss() {
    if (!saving) onclose();
  }

  $effect(() => nav.onBack(() => { dismiss(); return true; }));

  function changeSource(source: MetadataSource) {
    if (source === lookup.source || saving) return;
    lookup.select(source);
    draft = undefined;
    selected = null;
    collapsed = expanded = false;
  }

  function search(next = false, input = query) {
    if (!input.trim() || busy) return;
    collapsed = false;
    if (!next) {
      selected = null;
      draft = undefined;
      expanded = false;
    }
    return lookup.search(input, next);
  }

  function searchVndb() {
    changeSource("vndb");
    void search();
  }

  function refresh(id: string) {
    changeSource(sourceOf(id));
    void search(false, id);
  }

  async function save() {
    if (!selected || busy || !title.trim()) return;
    saving = true;
    lookup.error = "";
    try {
      const custom = draft ? await prepareCover(selected, draft) : null;
      const useDefault = draft === null;
      if (!inTauri) {
        const target = library.get(game.id);
        if (!target) return;
        target.vndb = selected;
        target.title = title.trim();
        target.brand = selected.developers.map((d) => d.name).join(" / ");
        target.year = Number(selected.released?.slice(0, 4)) || 0;
        if (custom || useDefault) target.customCover = custom?.data ?? null;
        target.nsfw ||= custom?.adult ?? false;
        delete library.revealed[target.id];
        target.coverUrl = target.customCover ?? selected.cover ?? selected.image?.thumbnail;
        target.nsfw ||= (selected.image?.sexual ?? 0) >= 1;
        onapplied?.();
        onclose();
        return;
      }
      const entry = await call<LibraryGame | null>("metadata_apply", {
        id: game.id, work: selected.id, title: title.trim(), custom, useDefault, quality: prefs.coverQuality,
      }, null);
      if (!entry) throw Error(t("请在启动器中关联游戏资料。"));
      library.put(entry);
      delete library.revealed[game.id];
      onapplied?.();
      onclose();
    } catch (e) {
      lookup.error = explainMetadata(e);
    } finally {
      saving = false;
    }
  }

  async function unlink() {
    saving = true;
    lookup.error = "";
    try {
      if (!inTauri) {
        const target = library.get(game.id);
        if (!target) return;
        target.vndb = null;
        target.brand = "";
        target.year = 0;
        target.coverUrl = target.customCover ?? undefined;
        onclose();
        return;
      }
      const entry = await call<LibraryGame | null>("metadata_unlink", { id: game.id }, null);
      if (entry) {
        library.put(entry);
        onclose();
      }
    } catch (e) {
      lookup.error = explainMetadata(e);
    } finally {
      saving = false;
    }
  }
</script>

{#snippet reference(id: string)}
  {@const url = workUrl(id)}
  {#if url}
    <a class="ext-link mono" href={url} target="_blank" rel="noreferrer">{workLabel(id)}</a>
  {:else}
    <span class="mono">{workLabel(id)}</span>
  {/if}
{/snippet}

<svelte:window
  onkeydown={(e) => {
    if (!editing && e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      dismiss();
    }
  }}
/>

{#if editing && selected}
  <CoverEditor novel={selected} draft={draft ?? null} onpick={(value) => (draft = value)} onclose={() => (editing = false)} />
{/if}
<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" aria-label={t("关闭")} onclick={dismiss}></button>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="vndb-heading">
    <header class="head">
      <h2 id="vndb-heading">{t("游戏资料")}</h2>
      <button type="button" class="icon-btn" aria-label={t("关闭")} onclick={dismiss} disabled={saving}>
        <Icon name="close" stroke={1.5} />
      </button>
    </header>

    <div class="body scroll">
      <div>
        <SettingsSeg label={t("资料来源")} variant={device.touch ? "phone-sheet" : "page"} value={lookup.source}
          options={metadataSources} onpick={changeSource} />
      </div>
      <form class="search-form" onsubmit={(e) => { e.preventDefault(); void search(); }}>
        <label class="field search-field">
          <Icon name="search" size={15} stroke={1.5} />
          <span class="sr">{lookup.placeholder}</span>
          <input
            bind:this={searchInput}
            lang="ja"
            placeholder={lookup.placeholder}
            bind:value={query}
            maxlength="200"
            disabled={busy}
          />
        </label>
        <button class="primary search-btn" disabled={busy || !query.trim()}>{t("搜索")}</button>
      </form>

      {#if game.vndb}
        <div class="linked-bar">
          {@render reference(game.vndb.id)}
          <div class="linked-acts">
            <button type="button" class="quiet sm" disabled={busy} onclick={() => refresh(game.vndb!.id)}>
              {t("刷新当前资料")}
            </button>
            <button type="button" class="quiet sm danger" disabled={busy} onclick={unlink}>
              {t("解除关联")}
            </button>
          </div>
        </div>
      {/if}

      {#if busy}
        <p class="status-note" role="status">{t("正在获取资料…")}</p>
      {/if}
      {#if lookup.error}
        <p class="err-note" role="alert">{lookup.error}</p>
      {/if}

      {#if shown.length > 0}
        <div class="results">
          {#each shown as vn (vn.id)}
            {@const names = workTitles(vn)}
            <button
              type="button"
              class="result"
              transition:slide={{ duration: 180 }}
              class:on={selected?.id === vn.id}
              disabled={busy}
              onclick={() => {
                if (selected?.id !== vn.id) draft = undefined;
                selected = vn;
                collapsed = true;
              }}
              aria-pressed={selected?.id === vn.id}
            >
              {#if vn.image}
                <span class="thumb">
                  <img
                    src={vn.image.thumbnail}
                    alt=""
                    class:blur={prefs.blurAdult && vn.image.sexual >= 1}
                    referrerpolicy="no-referrer"
                  />
                </span>
              {/if}
              <span class="info">
                <strong class="vn-title" lang={names.lang}>{names.main}</strong>
                {#if names.other}
                  <span class="vn-orig">{names.other}</span>
                {/if}
                <span class="vn-meta">
                  <span class="mono">{workLabel(vn.id)}</span>
                  <span>· {vn.released ?? "—"}</span>
                  {#if vn.developers.length}<span>· {vn.developers.map((d) => d.name).join(" / ")}</span>{/if}
                </span>
              </span>
            </button>
          {/each}
        </div>
      {/if}

      {#if lookup.searched && results.length === 0}
        <p class="empty-note">{t("没有找到作品")}</p>
      {/if}

      {#if !collapsed}<AdultGap {lookup} onswitch={searchVndb} />{/if}

      {#if (collapsed && selected) || (!expanded && results.length > FIRST) || lookup.more}
        <div class="list-acts">
          {#if collapsed && selected}
            <button type="button" class="quiet sm" disabled={busy} onclick={() => (collapsed = false)}>{t("更换作品")}</button>
          {:else if !expanded && results.length > FIRST}
            <button type="button" class="quiet sm" onclick={() => (expanded = true)}>{t("显示全部 {0} 个结果", results.length)}</button>
          {:else if lookup.more}
            <button type="button" class="quiet sm" disabled={busy} onclick={() => search(true)}>{t("加载更多")}</button>
          {/if}
        </div>
      {/if}

      {#if selected}
        {@const names = workTitles(selected)}
        <section class="detail">
          {#if draft}
            <div class="preview" style:--ratio={draft.ratio}>
              <img src={draft.choice.image.thumbnail} alt="" referrerpolicy="no-referrer"
                style:width={100 / draft.box.w + "%"} style:height={100 / draft.box.h + "%"}
                style:translate={(-100 * draft.box.x) + "% " + (-100 * draft.box.y) + "%"}
                class:blur={prefs.blurAdult && draft.choice.image.sexual >= 1} />
            </div>
          {/if}
          <div class="detail-head">
            <h3 lang={names.lang}>{names.main}</h3>
            {@render reference(selected.id)}
          </div>
          {#if selected.description}
            <p class="description scroll">{selected.description}</p>
          {/if}
          <div class="name-row">
            <label class="name-label">
              <span>{t("游戏库显示名称")}</span>
              <span class="field name-field">
                <input lang={names.lang} bind:value={title} disabled={busy} />
              </span>
            </label>
            <button
              type="button"
              class="quiet sm"
              disabled={busy}
              onclick={() => (title = names.main)}
            >
              {sourceOf(selected.id) === "vndb" ? t("使用作品原名") : t("使用作品标题")}
            </button>
          </div>
        </section>
      {/if}
    </div>

    <footer class="foot">
      {#if selected}
        <button type="button" class="quiet art" disabled={busy} onclick={() => editing = true}>{t("选择封面")}</button>
      {/if}
      <button type="button" class="quiet" onclick={dismiss} disabled={saving}>{t("关闭")}</button>
      {#if selected}
        <button type="button" class="primary" disabled={busy || !title.trim()} onclick={save}>{t("应用资料")}</button>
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
    padding: 12px;
  }
  .scrim {
    all: unset;
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.44);
    animation: fade 0.16s ease;
  }
  .dialog {
    position: relative;
    width: min(680px, calc(100vw - 32px));
    max-height: min(84vh, 760px);
    display: flex;
    flex-direction: column;
    background: var(--pop);
    color: var(--fg);
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 28px 76px rgba(0, 0, 0, 0.28), 0 2px 8px rgba(0, 0, 0, 0.08);
    overflow: hidden;
    animation: pop 0.18s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  .head {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 18px 16px 14px 24px;
    border-bottom: 1px solid var(--line);
  }
  h2 {
    margin: 0;
    font-size: 17px;
    line-height: 1.35;
    font-weight: 600;
  }
  .body {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
    padding: 18px 24px 22px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .search-form {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .search-field {
    flex: 1;
    min-width: 0;
    height: 38px;
    padding: 0 12px;
    border-radius: 10px;
  }
  .search-field:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .search-field input {
    font-size: 13.5px;
  }
  .search-btn {
    height: 38px;
    padding: 0 18px;
    white-space: nowrap;
  }
  .linked-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 12px;
    border-radius: 10px;
    background: var(--field);
  }
  .linked-acts {
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .ext-link {
    color: var(--fg2);
    text-decoration: none;
    font-size: 12px;
  }
  .ext-link:hover {
    color: var(--fg);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .status-note,
  .err-note,
  .empty-note {
    margin: 0;
    font-size: 13px;
    line-height: 1.5;
  }
  .status-note {
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    color: var(--fg2);
  }
  .err-note {
    padding: 10px 12px;
    border-radius: 10px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
  }
  .empty-note {
    padding: 18px 0;
    text-align: center;
    color: var(--fg3);
  }
  .results {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .result {
    all: unset;
    box-sizing: border-box;
    width: 100%;
    text-align: left;
    display: flex;
    align-items: flex-start;
    gap: 14px;
    padding: 10px 12px;
    border-radius: 11px;
    background: var(--field);
    color: var(--fg);
    cursor: pointer;
    transition: background-color 0.14s ease, box-shadow 0.14s ease;
  }
  .result:hover:not(:disabled) {
    background: var(--sel);
  }
  .result.on {
    background: color-mix(in srgb, var(--accent) 9%, var(--field));
    box-shadow: inset 0 0 0 1.5px var(--accent);
  }
  .result:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .thumb {
    flex: 0 0 auto;
    width: 52px;
    aspect-ratio: 5 / 7;
    border-radius: 5px;
    overflow: hidden;
    background: var(--sel);
    box-shadow: 0 0 0 1px var(--line);
  }
  .thumb img {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .blur {
    filter: blur(10px);
    transform: scale(1.2);
  }
  .info {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
    padding-top: 2px;
  }
  .vn-title {
    font-size: 14px;
    font-weight: 600;
    line-height: 1.35;
    color: var(--fg);
  }
  .vn-orig {
    font-size: 12.5px;
    line-height: 1.4;
    color: var(--fg2);
  }
  .vn-meta {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-top: 2px;
    font-size: 12px;
    color: var(--fg3);
  }
  .list-acts {
    display: flex;
    justify-content: flex-start;
  }
  .detail {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px;
    border-radius: 12px;
    background: var(--field);
  }
  .detail-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
  }
  h3 {
    margin: 0;
    font-size: 15px;
    font-weight: 600;
    line-height: 1.35;
  }
  .description {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.6;
    color: var(--fg2);
    white-space: pre-wrap;
    max-height: 140px;
    overflow: auto;
  }
  .name-row {
    display: flex;
    align-items: flex-end;
    flex-wrap: wrap;
    gap: 8px;
    padding-top: 4px;
    border-top: 1px solid var(--line);
  }
  .name-label {
    flex: 1 1 220px;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
  }
  .name-field {
    height: 36px;
    padding: 0 11px;
    border-radius: 9px;
    background: var(--pop);
    border: 1px solid var(--line);
  }
  .name-field:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .name-field input {
    font-size: 13.5px;
  }
  .quiet.sm {
    height: 32px;
    padding: 0 12px;
    border-radius: 16px;
    display: inline-flex;
    align-items: center;
    font-size: 12.5px;
    white-space: nowrap;
  }
  .quiet.danger {
    color: var(--danger);
  }
  .foot {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 8px;
    padding: 14px 24px 18px;
    border-top: 1px solid var(--line);
  }
  .foot .quiet {
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    display: inline-flex;
    align-items: center;
  }
  .preview {
    position: relative;
    overflow: hidden;
    align-self: center;
    aspect-ratio: var(--ratio);
    width: min(100%, 140px * var(--ratio));
    border-radius: 8px;
  }
  .preview img { position: absolute; inset: 0 auto auto 0; max-width: none; }
  .foot .art { margin-right: auto; color: var(--accent); }
  .foot { flex-wrap: wrap; }
  .foot .primary {
    height: 36px;
    padding: 0 20px;
    border-radius: 18px;
  }
  @media (max-width: 420px) {
    .body { padding: 14px; }
    .foot { padding: 12px; gap: 4px; }
    .foot .quiet, .foot .primary { padding: 0 10px; }
  }
  @keyframes fade {
    from { opacity: 0; }
    to { opacity: 1; }
  }
  @keyframes pop {
    from { opacity: 0; transform: translateY(6px) scale(0.985); }
    to { opacity: 1; transform: none; }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .dialog {
      animation: none;
    }
  }
</style>
