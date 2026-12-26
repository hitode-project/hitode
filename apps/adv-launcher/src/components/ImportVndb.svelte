<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { slide } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import { inTauri } from "../lib/bridge";
  import { OTHER_SOURCES, SOURCES, automaticSources, fromNovel, type Candidate, type Source } from "../lib/metadata";
  import { WorkSearch } from "../lib/metadata-link.svelte";
  import type { ImportPick } from "../lib/import-flow.svelte";
  import { previewNovels } from "../lib/fake-import";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { motionMs } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";
  import AdultGap from "./AdultGap.svelte";
  import ImportOption from "./ImportOption.svelte";
  import CoverEditor from "./CoverEditor.svelte";
  import MetadataGuide from "./MetadataGuide.svelte";

  let { pick, phone = false }: { pick: ImportPick; phone?: boolean } = $props();

  const floating = $derived(appearance.cardPanels);
  let query = $state(untrack(() => inTauri ? pick.title : ""));
  const lookup = new WorkSearch("vndb");
  let asking = $state(false);
  let editingCover = $state(false);

  const chosen = (work: Candidate) => work.source === pick.work?.source && work.id === pick.work.id;
  /** The chosen work stays listed even when a new search does not return it. */
  const rows = $derived(pick.work && !lookup.results.some(chosen) ? [pick.work, ...lookup.results] : lookup.results);
  /** A search first lists its best few; the rest wait for "显示全部". */
  const FIRST = 5;
  let expanded = $state(false);
  /** After a pick only the choice stays, so the page below is in reach. */
  let collapsed = $state(false);
  const shown = $derived(collapsed ? rows.filter(chosen) : expanded ? rows : rows.slice(0, FIRST));

  function pickWork(work: Candidate | null): void {
    pick.setWork(work);
    collapsed = work !== null;
  }

  /** Asks one source; `at` names it, so a click decides who hears the name. */
  async function search(next = false, at: Source = next ? lookup.source : "vndb"): Promise<void> {
    if (inTauri && !next && !query.trim()) return;
    collapsed = false;
    if (!next) expanded = false;
    await lookup.search(query, next, at);
  }

  /** Sources the player allowed step in when VNDB lists nothing. */
  async function searchAutomatically(): Promise<void> {
    const name = query;
    await search();
    for (const other of automaticSources(prefs)) {
      if (!lookup.searched || lookup.error || lookup.results.length || query !== name) return;
      await search(false, other);
    }
  }

  function answered(): void {
    asking = false;
    if (prefs.fetchVndb) void searchAutomatically();
  }

  onMount(() => {
    if (!inTauri) {
      lookup.seed(previewNovels().slice(0, 3).map(fromNovel));
      return;
    }
    if (!prefs.sourcesAsked) asking = true;
    else if (prefs.fetchVndb) void searchAutomatically();
  });

  const year = (vn: Candidate) => vn.released?.slice(0, 4);
</script>

<fieldset class:floating>
  <legend class="lbl">{t("作品资料")}{#if !inTauri} · {t("本地预览")}{/if}</legend>
  {#if !collapsed || !floating || !pick.work}
    <form class="linkf" class:phone onsubmit={(e) => { e.preventDefault(); void search(); }}>
      <input type="search" lang="ja" aria-label={lookup.placeholder} placeholder={lookup.placeholder} bind:value={query} maxlength="200" />
      <button class="quiet" disabled={lookup.busy || (inTauri && !query.trim())}>{t("搜索")}</button>
    </form>
  {/if}
  <div class="stack" aria-busy={lookup.busy}>
    {#if !collapsed || pick.work === null}
      <div class="item" transition:slide={{ duration: motionMs("base") }}>
        <ImportOption name="vndb" checked={pick.work === null} onpick={() => pickWork(null)}>
          <span class="name">{t("不关联")}</span>
        </ImportOption>
      </div>
    {/if}
    {#each shown as vn (vn.source + vn.id)}
      {@const image = chosen(vn) ? pick.cover?.choice.image ?? vn.image : vn.image}
      <div class="item" transition:slide={{ duration: motionMs("base") }}>
      <ImportOption name="vndb" checked={chosen(vn)} onpick={() => pickWork(vn)}>
        <span class="thumb">
          {#if image}<img src={image.thumbnail} alt="" class:blur={prefs.blurAdult && image.sexual >= 1} referrerpolicy="no-referrer" />{/if}
        </span>
        <span class="text">
          <span class="name" lang={textLang(vn.title)}>{vn.title}</span>
          <span class="meta" lang="ja">{[SOURCES[vn.source].name, year(vn), vn.developers.map((d) => d.name).join(" / ")].filter(Boolean).join(" · ")}</span>
        </span>
      </ImportOption>
      </div>
    {/each}
  </div>
  {#if pick.work?.novel && !pick.addedId && pick.chosenInLibrary === null}
    <button class="quiet more select-art" disabled={pick.adding} onclick={() => editingCover = true}>{t("选择封面")}</button>
  {/if}
  {#if collapsed && rows.length > 0}
    <button class="quiet more" onclick={() => (collapsed = false)}>{t("更换作品")}</button>
  {:else if lookup.busy}
    <div class="note" role="status">{t("正在搜索…")}</div>
  {:else if lookup.error}
    <div class="note err" role="alert">{lookup.error}</div>
  {:else if lookup.searched && lookup.results.length === 0}
    <div class="note" role="status">{t("没有找到作品")}</div>
  {:else if !expanded && rows.length > FIRST}
    <button class="quiet more" onclick={() => (expanded = true)}>{t("显示全部 {0} 个结果", rows.length)}</button>
  {:else if lookup.more}
    <button class="quiet more" onclick={() => void search(true)}>{t("加载更多")}</button>
  {/if}
  {#if !collapsed}<div class="gap"><AdultGap {lookup} onswitch={() => void search(false, "vndb")} /></div>{/if}
  {#if !collapsed && !lookup.busy && (lookup.searched || !inTauri)}
    <div class="others">
      {#each (["vndb", ...OTHER_SOURCES] as const).filter((other) => other !== lookup.source) as other (other)}
        <button class="quiet" disabled={inTauri && !query.trim()} onclick={() => void search(false, other)}>{t("在 {0} 搜索", SOURCES[other].name)}</button>
      {/each}
    </div>
  {/if}
  {#if pick.linkError}<div class="note err" role="alert">{pick.linkError}</div>{/if}
</fieldset>

{#if editingCover && pick.work?.novel}
  <CoverEditor novel={pick.work.novel} draft={pick.cover} onpick={(draft) => pick.setCover(draft)} onclose={() => editingCover = false} />
{/if}
{#if asking}<MetadataGuide ondone={answered} />{/if}

<style>
  fieldset {
    all: unset;
    display: block;
  }
  .floating .lbl { color: var(--accent); font-weight: 600; }
  .floating .linkf { background: var(--control-fill); border-radius: 22px; }
  .floating .thumb { border-radius: 8px; width: auto; max-width: 78px; }
  .floating .thumb img { width: auto; max-width: 78px; }
  .floating .name { white-space: normal; overflow-wrap: anywhere; }
  .floating .text { padding-block: 8px; }
  .lbl {
    margin: 0 0 12px;
    padding: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  .linkf {
    display: flex;
    align-items: center;
    gap: 8px;
    height: 44px;
    margin-bottom: 8px;
    padding: 0 6px 0 14px;
    border-radius: 10px;
    background: var(--field);
  }
  .linkf:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .linkf input {
    all: unset;
    flex: 1;
    min-width: 0;
    font-size: 13px;
    color: var(--fg);
  }
  .linkf.phone input {
    font-size: 14px;
  }
  @media (max-width: 319px) {
    .linkf.phone {
      flex-wrap: wrap;
      justify-content: flex-end;
      gap: 0;
      height: auto;
      padding-block: var(--label-gap);
    }
    .linkf.phone input { flex-basis: 100%; min-height: var(--control-height); }
  }
  .linkf input::placeholder {
    color: var(--fg3);
  }
  .linkf button:disabled {
    color: var(--fg3);
    cursor: default;
  }
  .stack {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .thumb {
    flex: 0 0 auto;
    width: 32px;
    height: 44px;
    margin: 6px 0;
    border-radius: 3px;
    overflow: hidden;
    background: var(--field);
  }
  .thumb img {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .thumb img.blur {
    filter: blur(6px);
    transform: scale(1.3);
  }
  .text {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }
  .name {
    font-size: 14px;
    color: var(--fg);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .note {
    padding: 10px 16px 0;
    font-size: 13px;
    color: var(--fg3);
  }
  .note.err {
    color: var(--danger);
  }
  .select-art { color: var(--accent); background: var(--sel); padding: 7px 14px; border-radius: 20px; font-weight: 600; }
  .others { display: flex; flex-wrap: wrap; gap: 4px; margin: 6px 0 0 8px; }
  .more {
    margin: 6px 0 0 8px;
  }
</style>
