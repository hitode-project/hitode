<script lang="ts" module>
  let remembered = { searching: false, query: "", scrollTop: 0 };
</script>

<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { cubicOut } from "svelte/easing";
  import { fly, type TransitionConfig } from "svelte/transition";
  import DetailExtras from "../components/DetailExtras.svelte";
  import DetailMetadata from "../components/DetailMetadata.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import EmptyLibrary from "../components/EmptyLibrary.svelte";
  import LibraryFilters from "../components/LibraryFilters.svelte";
  import LibraryGrid from "../components/LibraryGrid.svelte";
  import ResumeGame from "../components/ResumeGame.svelte";
  import DetailCover from "../components/DetailCover.svelte";
  import GameActions from "../components/GameActions.svelte";
  import Icon from "../components/Icon.svelte";
  import UnsentNotice from "../components/UnsentNotice.svelte";
  import UpdateNotice from "../components/UpdateNotice.svelte";
  import AndroidStorageBanner from "../components/AndroidStorageBanner.svelte";
  import JitBanner from "../components/JitBanner.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import PhoneArrangeSheet from "../components/PhoneArrangeSheet.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { lastPlayedGame } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { device } from "../lib/device.svelte";
  import { gridZoom } from "../lib/grid-zoom";
  import { watchOverlap } from "../lib/reflow";
  import { appearance, prefs, savePrefs } from "../lib/prefs.svelte";
  import { bylineLabel } from "../lib/format";
  import { showLastGame } from "../lib/last-game.svelte";
  import { library, type LibraryView } from "../lib/library.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { Game, LibraryFilter, PlayabilityFilter } from "../lib/types";
  import { motionMs } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";

  let { filter, view }: { filter: LibraryFilter; view: LibraryView } = $props();

  const floating = $derived(appearance.floatingLibrary);
  let toolbar = $state<HTMLElement>();
  let overArt = $state(false);
  let tint = $state<number>();

  let searching = $state(remembered.searching);
  let query = $state(remembered.query);
  let searchInput = $state<HTMLInputElement | null>(null);
  let grid = $state<HTMLElement>();
  let scrollTop = remembered.scrollTop;
  /** Play the detail-page entrance only when opened from the grid, not when restored by a back transition. */
  let animateDetail = $state(false);
  let manageId = $state<string | null>(null);
  /** "已从游戏库移除" with undo, shown for a few seconds after a removal. */
  const undoToast = $derived(view.removal);
  let removeError = $state("");

  $effect(() => {
    if (!undoToast || undoToast.busy) return;
    const timer = setTimeout(() => (view.removal = null), 5000);
    return () => clearTimeout(timer);
  });

  /** The order shown while a card is dragged. */
  let preview = $state<string[] | null>(null);
  const search = $derived(searching ? query : "");
  const items = $derived(library.visible(filter, search, preview));
  const playCounts = $derived(library.playabilityCounts(filter, search));
  const playLabel = $derived(
    prefs.libraryPlayability === "playable"
      ? t("可玩")
      : prefs.libraryPlayability === "unplayable"
        ? t("不可玩")
        : t("状态"),
  );
  const unlinkedCount = $derived(library.games.reduce((count, g) => count + (g.offline === "unlinked" ? 1 : 0), 0));
  let arranging = $state(false);

  function setPlayability(mode: PlayabilityFilter) {
    prefs.libraryPlayability = mode;
    savePrefs();
  }

  const size = new CardSize("cardPhone", 56, 200);
  $effect(() => {
    size.scroller = grid;
  });
  const current = $derived<Game | undefined>(view.detailOpen && view.selectedId ? library.get(view.selectedId) : undefined);
  const managed = $derived(manageId ? library.get(manageId) : undefined);
  const resume = $derived(floating ? lastPlayedGame(library.games.filter((game) => !game.offline && !permissionBlocked(game))) : undefined);

  $effect(() => {
    if (floating && toolbar && grid && size.grid) {
      return watchOverlap(toolbar, grid, size.grid, (over) => { overArt = over; });
    }
  });

  function toggleSearch() {
    searching = !searching;
    query = "";
    if (searching) queueMicrotask(() => searchInput?.focus());
  }

  async function remove(game: Game) {
    try {
      await library.remove(game.id);
      removed(game, false);
    } catch (error) {
      removeError = String(error);
    }
  }

  function openDetail(id: string) {
    removeError = "";
    animateDetail = true;
    view.selectedId = id;
    view.detailOpen = true;
  }

  function closeDetail() {
    animateDetail = false;
    view.clearSelection();
  }

  // Fade the stationary glass and slide only the content. Animating an
  // inherited custom property invalidates every descendant on each frame.
  function detailPage(node: Element, part: "page" | "body") {
    const body = part === "body";
    return ((options?: { direction: "in" | "out" }) => {
      if (body && !floating) return { duration: 0 };
      if (!body) node.setAttribute("data-moving", "");
      const leaving = options?.direction === "out";
      const entrance = animateDetail ? motionMs(floating ? "slow" : "medium") : 0;
      return {
        duration: leaving ? motionMs("base") : entrance,
        easing: cubicOut,
        css: (t: number, u: number) => body
          ? `transform: translate3d(0, ${u * 36}px, 0)`
          : `opacity: ${t};` + (floating ? "" : `transform: translateX(${u * 24}px)`),
      };
    }) as () => TransitionConfig;
  }

  function removed(game: Game, deletedFiles: boolean) {
    closeDetail();
    manageId = null;
    view.removed(game, deletedFiles);
  }

  onMount(() => {
    if (grid) grid.scrollTop = scrollTop;
    showLastGame(grid);
  });

  onDestroy(() => {
    remembered = { searching, query, scrollTop };
  });

  // The back gesture closes the detail page, then the search field; the
  // manage sheet registers its own handler while it is open.
  const canDismissLibrary = $derived(!!current || searching);
  $effect(() => {
    if (!canDismissLibrary) return;
    return nav.onBack(() => {
      if (current) closeDetail();
      else toggleSearch();
      return true;
    });
  });

  // Controller Y opens the game's manage sheet from the detail page or focused card.
  $effect(() => {
    if (manageId || arranging) return;
    return spatialNav.onMore(() => {
      const target = current?.id ?? document.activeElement?.closest<HTMLElement>(".card[data-id]")?.dataset.id;
      if (!target) return false;
      manageId = target;
      return true;
    });
  });
</script>

<svelte:window onkeydown={(event) => {
  if (event.key === "Escape" && !event.defaultPrevented && !event.isComposing && current && !manageId) {
    event.preventDefault();
    nav.requestBack();
  }
}} />

{#snippet searchField()}
  <label class="field" class:search-pill={floating} class:nav-capsule={floating} class:active-search={floating}>
    <Icon name="search" size={floating ? 18 : 16} stroke={1.6} />
    <span class="sr">{t("搜索")}</span>
    <input type="search" placeholder={t("搜索标题或品牌")} bind:this={searchInput} bind:value={query}
      onkeydown={(event) => {
        if (event.key === "Escape" && !event.isComposing && !query) toggleSearch();
      }} />
    {#if query}
      <button type="button" class="clear-search" aria-label={t("清除")} onclick={() => { query = ""; searchInput?.focus(); }}>
        <Icon name="close" size={14} stroke={1.7} />
      </button>
    {/if}
  </label>
{/snippet}

{#snippet cancelSearch()}
  <button class="quiet" inert={!searching} onclick={toggleSearch}>{t("取消")}</button>
{/snippet}

{#snippet categories()}
  <div class="chips" role="group" aria-label={t("分类")}>
    <LibraryFilters variant="chips" {filter} count={items.length} />
    {#if library.games.length > 0}
      <label class="chip play-chip" class:on={prefs.libraryPlayability !== "all"}>
        <span>{playLabel}</span>
        <Icon name="chevron-down" size={13} stroke={1.6} />
        <select
          value={prefs.libraryPlayability}
          onchange={(e) => setPlayability(e.currentTarget.value as PlayabilityFilter)}
          aria-label={t("可玩状态")}
        >
          <option value="all">{t("全部状态（{0}）", playCounts.all)}</option>
          <option value="playable">{t("仅可玩（{0}）", playCounts.playable)}</option>
          <option value="unplayable">{t("不可玩（{0}）", playCounts.unplayable)}</option>
        </select>
      </label>
      <button
        type="button"
        class="chip chip-icon"
        class:spinning={library.refreshing}
        disabled={library.refreshing}
        aria-label={t("刷新可玩状态")}
        onclick={() => void library.refreshAvailability()}
      >
        <Icon name="refresh" size={14} stroke={1.6} />
      </button>
      <button class="chip arrange" aria-haspopup="dialog" onclick={() => (arranging = true)}>
        <span>{t("排列")}</span>
        <Icon name="chevron-down" size={14} stroke={1.6} />
      </button>
    {/if}
  </div>
{/snippet}

{#if library.games.length === 0}
  <!-- The same categories and records as the sidebar, so shrinking a window
       to this layout keeps them in reach. -->
  <header class="top">
    <h1>{t("游戏库")}</h1>
    <button class="icon-btn" aria-label={t("游玩统计")} onclick={() => nav.go({ name: "stats" })}>
      <Icon name="chart" size={20} stroke={1.5} />
    </button>
    <button
      class="icon-btn settings-btn"
      aria-label={cloudSync.attentionTone !== "none" ? `${t("设置")} (${t("存档与同步")})` : t("设置")}
      onclick={() => nav.go({ name: "settings" })}
    >
      <Icon name="sliders" size={20} stroke={1.5} />
      {#if cloudSync.attentionTone !== "none"}
        <span class="sync-dot" class:danger={cloudSync.attentionTone === "danger"} aria-hidden="true"></span>
      {/if}
    </button>
  </header>
  <JitBanner />
  <UpdateNotice />
  <UnsentNotice />
  <AndroidStorageBanner />
  {@render categories()}
  <EmptyLibrary />
{:else}
  <header class="top" class:floating class:searching class:over-art={overArt} bind:this={toolbar} inert={!!current}>
    <h1 class:sr={floating}>{t("游戏库")}</h1>
    {#if floating && searching}
      {@render searchField()}
    {:else if floating}
      <div class="left-tools">
        <button class="search-icon nav-capsule" aria-label={t("搜索")} onclick={toggleSearch}>
          <Icon name="search" size={18} stroke={1.6} />
        </button>
        <div class="play-capsule nav-capsule">
          <label class="play-pick" class:active={prefs.libraryPlayability !== "all"}>
            <span class="play-icon">
              <Icon name="filter" size={15} stroke={1.6} />
              {#if prefs.libraryPlayability !== "all"}<span class="filter-dot" aria-hidden="true"></span>{/if}
            </span>
            <span class="play-text">{playLabel}</span>
            <span class="play-chev"><Icon name="chevron-down" size={13} stroke={1.6} /></span>
            <select
              value={prefs.libraryPlayability}
              onchange={(e) => setPlayability(e.currentTarget.value as PlayabilityFilter)}
              aria-label={t("可玩状态")}
            >
              <option value="all">{t("全部状态（{0}）", playCounts.all)}</option>
              <option value="playable">{t("仅可玩（{0}）", playCounts.playable)}</option>
              <option value="unplayable">{t("不可玩（{0}）", playCounts.unplayable)}</option>
            </select>
          </label>
          <span class="cap-sep" aria-hidden="true"></span>
          <button
            type="button"
            class="play-refresh"
            class:spinning={library.refreshing}
            disabled={library.refreshing}
            aria-label={t("刷新可玩状态")}
            onclick={() => void library.refreshAvailability()}
          >
            <Icon name="refresh" size={15} stroke={1.6} />
          </button>
        </div>
      </div>
    {/if}
    <div class="tools" class:nav-capsule={floating} inert={floating && searching}>
      {#if floating}
        <button class="icon-btn" aria-label={t("排列")} aria-haspopup="dialog" onclick={() => (arranging = true)}>
          <svg width="19" height="19" viewBox="0 0 18 18" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><path d="M2 4h14M2 9h10M2 14h6"/></svg>
        </button>
      {:else}
        <button class="icon-btn" aria-label={t("搜索")} aria-pressed={searching} onclick={toggleSearch}>
          <Icon name="search" size={20} stroke={1.5} />
        </button>
      {/if}
      <button class="icon-btn" aria-label={t("游玩统计")} onclick={() => nav.go({ name: "stats" })}>
        <Icon name="chart" size={20} stroke={1.5} />
      </button>
      <AddGameButton compact />
      <button
      class="icon-btn settings-btn"
      aria-label={cloudSync.attentionTone !== "none" ? `${t("设置")} (${t("存档与同步")})` : t("设置")}
      onclick={() => nav.go({ name: "settings" })}
    >
        <Icon name="sliders" size={20} stroke={1.5} />
        {#if cloudSync.attentionTone !== "none"}
          <span class="sync-dot" class:danger={cloudSync.attentionTone === "danger"} aria-hidden="true"></span>
        {/if}
      </button>
    </div>
    {#if floating}
      {@render cancelSearch()}
      <nav class="dock nav-capsule" data-pad-tabs aria-label={t("分类")}>
        <LibraryFilters variant="dock" {filter} />
      </nav>
    {/if}
  </header>
  <JitBanner />
  <UpdateNotice />
  <UnsentNotice />
  <AndroidStorageBanner />

  {#if searching && !floating}
    <div class="search" transition:fly={{ y: -8, duration: motionMs("fast") }}>
      {@render searchField()}
      {@render cancelSearch()}
    </div>
  {:else if !floating}
    {@render categories()}
  {/if}

  <main class="grid-wrap" class:floating class:reserve={!!resume && !view.dismissed}
    class:occluded={!!current && !floating} inert={!!current} bind:this={grid}
    onscroll={(event) => scrollTop = Math.max(0, event.currentTarget.scrollTop)}
    use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: (scale, at) => size.pinch(scale, at), onend: () => size.pinchEnd() }}>
    {#if unlinkedCount > 0}
      <button type="button" class="match" onclick={() => nav.go({ name: "save-sync" }, { matchUnlinked: true })}>
        {t("关联 {0} 款", unlinkedCount)}
      </button>
    {/if}
    <LibraryGrid phone {size} {items} {filter} query={search} bind:preview
      onhold={(id) => (manageId = id)} onpick={(game) => openDetail(game.id)} />
  </main>
  {#if resume && !current}
    <ResumeGame phone game={resume} scroller={grid} ondismiss={view.dismiss}
      visible={!view.dismissed && !searching && !undoToast}
      now={library.now} onexpand={(game) => openDetail(game.id)} />
  {/if}
{/if}

{#if current}
  {@const game = current}
  {@const blocked = permissionBlocked(game)}
  <div
    class="page"
    class:floating
    class:cover-wash={!floating}
    style:--cover-hue={tint}
    role="dialog"
    aria-label={t("游戏详情")}
    transition:detailPage={"page"}
    onintroend={(event) => event.currentTarget.removeAttribute("data-moving")}
  >
    <div class="page-body" transition:detailPage={"body"}>
      <div class="back">
        <button class="icon-btn" onclick={closeDetail} aria-label={t("返回游戏库")}>
          <Icon name="chevron-left" size={22} stroke={1.6} />
        </button>
      </div>
      <div class="detail-grid" class:cover-wash={floating} class:theme-panel={floating}>
        <div class="hero">
          <DetailCover {game} ontint={(hue) => { tint = hue; }} />
          <h2 lang={textLang(game.title)} data-title={game.id}>{game.title}</h2>
          {#if bylineLabel(game.brand, game.year)}<div class="byline" lang={textLang(game.brand)}>{bylineLabel(game.brand, game.year)}</div>{/if}
        </div>

        <div class="detail-col">
          <GameActions {game} phone>
            <button class="ghost" aria-label={t("更多操作")} aria-haspopup="dialog" onclick={() => (manageId = game.id)}>
              <Icon name="more" size={18} />
            </button>
          </GameActions>
          {#if game.offline === "missing" && !blocked}
            <button class="quiet remove" onclick={() => remove(game)}>{t("从游戏库移除")}</button>
            {#if removeError}<p role="alert">{removeError}</p>{/if}
          {/if}

          <DetailMetadata {game} phone />
          <DetailExtras {game} phone />
        </div>
      </div>
    </div>
  </div>
{/if}

{#if managed}
  {@const target = managed}
  <PhoneManageSheet game={managed} returnTo={current?.id ?? null} inDetail={current !== null} onclose={() => (manageId = null)} onremoved={(deleted) => removed(target, deleted)} />
{/if}

{#if arranging}
  <PhoneArrangeSheet choices={size.choices} columns={size.columns} oncolumns={(n) => size.set(n)} onclose={() => (arranging = false)} />
{/if}

{#if undoToast}
  <div class="toast" role="status" transition:fly={{ y: 16, duration: motionMs("base") }}>
    <span style="flex: 1">{t(undoToast.failed ? "撤销失败，请重试。" : "已从游戏库移除")}</span>
    <button disabled={undoToast.busy} onclick={() => void view.undoRemoval()}>{t("撤销")}</button>
  </div>
{/if}

<style>
  .top:not(.floating) .tools { display: contents; }
  .top.floating {
    position: relative;
    z-index: 3;
    display: grid;
    /* Four 40px targets plus the capsule inset on both sides. */
    --tools-width: calc(4 * 40px + 10px);
    grid-template-columns: minmax(0, 1fr) minmax(min-content, var(--tools-width));
    gap: 8px;
    padding: calc(var(--safe-top) + 12px) calc(var(--safe-right) + 14px) 0 calc(var(--safe-left) + 14px);
  }
  .top.floating .left-tools {
    grid-area: 1 / 1;
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .top.floating .search-icon {
    flex: none;
    width: 48px;
    height: 48px;
    padding: 0;
    justify-content: center;
    align-items: center;
    color: var(--fg2);
    cursor: pointer;
  }
  .top.floating .play-capsule {
    container-type: inline-size;
    flex: 1 1 auto;
    min-width: 0;
    height: 48px;
    padding: 0 4px 0 6px;
    align-items: center;
    gap: 2px;
    color: var(--fg);
  }
  .top.floating .play-pick {
    position: relative;
    flex: 1 1 auto;
    min-width: 0;
    height: 100%;
    padding-inline: 4px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 3px;
    font-size: var(--text-body);
    font-weight: 500;
    font-variant-numeric: tabular-nums;
    cursor: pointer;
  }
  .top.floating .play-pick.active {
    color: color-mix(in srgb, var(--accent) 88%, var(--fg));
    font-weight: 600;
  }
  .top.floating .play-icon {
    position: relative;
    display: none;
    place-items: center;
  }
  .top.floating .filter-dot {
    position: absolute;
    top: -2px;
    right: -3px;
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--accent);
  }
  .top.floating .play-chev {
    display: inline-flex;
    align-items: center;
  }
  .top.floating .play-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  @container (max-width: 112px) {
    .top.floating .play-text,
    .top.floating .play-chev {
      display: none;
    }
    .top.floating .play-icon {
      display: grid;
    }
  }
  @container (max-width: 132px) {
    .top.floating .play-text:not(:lang(zh)),
    .top.floating .play-pick:not(:lang(zh)) .play-chev {
      display: none;
    }
    .top.floating .play-pick:not(:lang(zh)) .play-icon {
      display: grid;
    }
  }
  @media (max-width: 348px) {
    .top.floating {
      --tools-width: calc(4 * 36px + 10px);
      gap: 6px;
      padding-inline: calc(var(--safe-left) + 10px) calc(var(--safe-right) + 10px);
    }
    .top.floating .left-tools { gap: 6px; }
    .top.floating .search-icon { width: 44px; height: 44px; }
    .top.floating .play-capsule,
    .top.floating .tools,
    .top.floating .search-pill { height: 44px; }
    .top.floating .icon-btn,
    .floating .tools :global(.add-game > button) { width: 36px; height: 36px; }
    .top.floating .play-refresh { width: 30px; height: 30px; }
  }
  .top.floating .play-pick select,
  .play-chip select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .top.floating .play-pick:has(select:focus-visible),
  .play-chip:has(select:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
    border-radius: var(--radius-pill);
  }
  .top.floating .cap-sep {
    flex: none;
    width: 1px;
    height: 16px;
    background: var(--line);
  }
  .top.floating .play-refresh {
    all: unset;
    box-sizing: border-box;
    flex: none;
    width: 34px;
    height: 34px;
    display: grid;
    place-items: center;
    border-radius: 50%;
    color: var(--fg2);
    cursor: pointer;
  }
  .top.floating .play-refresh:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .top.floating .play-refresh:disabled,
  .chip-icon:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .play-refresh.spinning :global(svg),
  .chip-icon.spinning :global(svg) {
    animation: phone-spin 0.75s linear infinite;
  }
  @keyframes phone-spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) {
    .play-refresh.spinning :global(svg),
    .chip-icon.spinning :global(svg) { animation: none; }
  }
  .top.floating .search-pill {
    grid-area: 1 / 1;
    position: relative;
    z-index: 1;
    --nav-inset: 5px;
    min-width: 0;
    height: 48px;
    padding-inline: clamp(12px, 4vw, 16px);
    align-items: center;
    gap: 9px;
    color: var(--fg2);
    font-size: 15px;
    cursor: text;
  }
  /* Overlay across the tools column while searching to avoid animating grid tracks. */
  .top.floating .search-pill.active-search {
    grid-area: 1 / 1 / 2 / 3;
    margin-right: 58px;
    z-index: 2;
    animation: pill-in var(--motion-base) var(--ease-enter);
  }
  @keyframes pill-in {
    from { opacity: 0.72; transform: translateX(-8px); }
  }
  input::-webkit-search-cancel-button {
    display: none;
  }
  .clear-search {
    all: unset;
    flex: none;
    width: 28px;
    height: 28px;
    margin-right: -4px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    color: var(--fg3);
    cursor: pointer;
  }
  .clear-search:active {
    background: var(--hover);
    color: var(--fg);
  }
  .search-pill input { font-size: 16px; }
  .search-pill:focus-within { outline: 2px solid var(--accent); }
  .top.floating .quiet {
    grid-area: 1 / 2;
    justify-self: end;
    white-space: nowrap;
    padding: 12px 8px;
    font-size: 15px;
  }
  .top.floating .tools {
    display: flex;
    --nav-inset: 5px;
    grid-area: 1 / 2 / 2 / 3;
    position: absolute;
    top: 0;
    right: 0;
    width: var(--tools-width);
    z-index: 1;
    transform-origin: right center;
    align-items: center;
    gap: 0;
  }
  .top.floating :is(.tools, .quiet)[inert] {
    opacity: 0;
    visibility: hidden;
    transform: scale(.92);
  }
  @media (prefers-reduced-motion: reduce) {
    .top.floating :is(.tools, .quiet) { transition: none; }
  }
  @media (prefers-reduced-motion: no-preference) {
    .top.floating :is(.tools, .quiet) {
      transition: opacity var(--motion-fast) ease-out .06s, transform var(--motion-base) ease-out .04s, visibility 0s .04s;
    }
    .top.floating :is(.tools, .quiet)[inert] {
      transition: opacity var(--motion-press) ease-in, transform var(--motion-fast) ease-in, visibility 0s var(--motion-fast);
    }
  }
  .top.floating .icon-btn,
  .floating .tools :global(.add-game > button) {
    width: 40px;
    height: 40px;
    border-radius: 50%;
    color: var(--fg);
  }
  .top.floating .tools {
    height: 48px;
  }
  .dock {
    --nav-height: 52px;
    grid-column: 1 / -1;
    container-type: inline-size;
  }
  @media (max-height: 540px) {
    .top.floating { row-gap: 8px; padding-top: calc(var(--safe-top) + 6px); }
    .dock { --nav-height: 46px; }
  }
  .grid-wrap.floating { overflow-anchor: none; padding: 10px 16px calc(var(--safe-bottom) + 24px); }
  .grid-wrap .match {
    all: unset;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    margin: 0 0 12px;
    padding: 0 var(--action-padding);
    height: var(--action-height-sm);
    border-radius: var(--radius-pill);
    background: color-mix(in srgb, var(--accent) 12%, transparent);
    color: color-mix(in srgb, var(--accent) 88%, var(--fg));
    font-size: var(--text-caption);
    font-weight: 500;
    cursor: pointer;
  }
  .grid-wrap .match:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .grid-wrap.floating.reserve { padding-bottom: calc(var(--safe-bottom) + 106px); }
  /* Let covers fade under the toolbar, but never under an intervening notice. */
  .top.floating + .grid-wrap {
    --overlap: 76px;
    --fade: linear-gradient(transparent, #0001 calc(var(--overlap) * .24),
      #0005 calc(var(--overlap) * .54), #000c calc(var(--overlap) * .86), #000 var(--overlap));
    margin-top: calc(-1 * var(--overlap));
    padding-top: calc(var(--overlap) + 20px);
    scroll-padding-top: calc(var(--overlap) + 20px);
    -webkit-mask-image: var(--fade);
    mask-image: var(--fade);
  }
  @media (prefers-reduced-motion: no-preference) {
    .dock { transition: translate var(--motion-medium) ease-out; }
    .over-art .dock { translate: 0 -3px; }
  }
  .top {
    flex: 0 0 auto;
    padding: calc(var(--safe-top) + 12px) 8px 0 20px;
    display: flex;
    align-items: center;
  }
  h1 {
    margin: 0;
    flex: 1;
    font-size: 30px;
    line-height: 40px;
    font-weight: 700;
    letter-spacing: 0.01em;
  }
  .icon-btn {
    width: 44px;
    height: 44px;
    border-radius: 22px;
    color: var(--fg);
  }
  .icon-btn[aria-pressed="true"] {
    background: var(--field);
  }
  .chips {
    flex: 0 0 auto;
    display: flex;
    gap: 8px;
    padding: 14px 20px 18px;
    overflow-x: auto;
    scrollbar-width: none;
  }
  .chips :global(.chip) {
    all: unset;
    box-sizing: border-box;
    height: 32px;
    padding: 0 14px;
    display: flex;
    align-items: center;
    border-radius: 16px;
    background: var(--field);
    color: var(--fg2);
    font-size: 13px;
    white-space: nowrap;
    cursor: pointer;
    transition: background-color var(--motion-base) ease, color var(--motion-base) ease;
  }
  .chips :global(.chip.on) {
    background: var(--fg);
    color: var(--bg);
    font-weight: 500;
  }
  .play-chip {
    flex: none;
    position: relative;
    gap: 3px;
    font-variant-numeric: tabular-nums;
  }
  .chip-icon {
    flex: none;
    width: 32px;
    padding: 0;
    justify-content: center;
  }
  .chip.arrange {
    gap: 4px;
    margin-left: auto;
    padding-right: 10px;
    background: none;
    color: var(--fg2);
  }
  .chips :global(.chip:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .search {
    display: flex;
    gap: 8px;
    flex: 0 0 auto;
    margin: 12px 20px 16px;
  }
  .search .field {
    flex: 1;
    min-width: 0;
    height: 40px;
    border-radius: 12px;
  }
  .search input {
    font-size: 15px;
  }
  .grid-wrap {
    flex: 1 1 0;
    min-height: 0;
    overflow: hidden auto;
    padding: 0 20px calc(var(--safe-bottom) + 24px);
  }
  .grid-wrap.occluded {
    visibility: hidden;
  }
  .page {
    position: absolute;
    inset: 0;
    z-index: 5;
    overflow: hidden;
    overflow: clip;
  }
  .page.floating {
    background-color: var(--bg);
    background-color: var(--glass-fill);
    -webkit-backdrop-filter: var(--glass-blur);
    backdrop-filter: var(--glass-blur);
  }
  /* Chromium repeats layout for native selects on each ancestor transform.
     The metadata labels paint their own value and arrow. Keep the transparent
     hit targets in place and skip only their interiors during motion. */
  :global(:root:is([data-platform="android"], [data-simulated])) .page:global([data-moving]) :global(.meta select) {
    content-visibility: hidden;
    width: 100%;
    height: 100%;
  }
  .floating .detail-grid { padding: 20px; box-sizing: border-box; }
  .page-body, .grid-wrap.floating { scrollbar-width: none; }
  .page-body::-webkit-scrollbar, .grid-wrap.floating::-webkit-scrollbar { display: none; }
  .back { display: flex; margin-left: -12px; }
  .floating .back { margin-left: 2px; }
  .floating .back .icon-btn { background: var(--panel); box-shadow: var(--shadow); }
  @media (min-height: 541px), (max-width: 539px) {
    .floating .page-body { padding-inline: 12px; }
    .floating .detail-grid { margin-top: 22vh; }
    .floating .hero { --hero-height: min(38vh, 320px); margin-top: max(-18vh, -156px); }
    .floating .hero h2 { overflow-wrap: anywhere; }
  }
  .page-body {
    position: relative;
    height: 100%;
    box-sizing: border-box;
    overflow-y: auto;
    padding: calc(var(--safe-top) + 6px) 20px calc(var(--safe-bottom) + 24px);
    display: flex;
    flex-direction: column;
  }
  .hero {
    --hero-height: 224px;
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    margin-top: 6px;
  }
  .hero h2 {
    margin: 22px 0 6px;
    font-size: 22px;
    line-height: 1.35;
    font-weight: 600;
    text-wrap: balance;
  }
  .byline {
    font-size: 13px;
    color: var(--fg2);
  }
  .detail-grid,
  .detail-col {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  .quiet {
    height: 44px;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    padding: 0 14px;
    border-radius: 22px;
    font-size: 14px;
  }
  .remove {
    align-self: center;
    margin-top: 10px;
  }
  .toast {
    position: absolute;
    left: 16px;
    right: 16px;
    bottom: calc(var(--safe-bottom) + 8px);
    z-index: 7;
    display: flex;
    align-items: center;
    gap: 8px;
    min-height: 52px;
    padding: 0 6px 0 18px;
    border-radius: 16px;
    background: var(--fg);
    color: var(--bg);
    font-size: 14px;
    box-shadow: 0 10px 30px rgba(0, 0, 0, 0.25);
  }
  .toast button {
    all: unset;
    box-sizing: border-box;
    height: 44px;
    padding: 0 14px;
    display: flex;
    align-items: center;
    border-radius: 22px;
    font-weight: 500;
    cursor: pointer;
  }
  .toast button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  /* Landscape phones: side-by-side detail layout so cover, actions and metadata all fit on screen. */
  @media (max-height: 540px) and (min-width: 540px) {
    .page-body {
      padding: calc(var(--safe-top) + 4px) max(20px, var(--safe-right)) calc(var(--safe-bottom) + 16px) max(20px, var(--safe-left));
    }
    .detail-grid {
      display: grid;
      grid-template-columns: 184px minmax(0, 1fr);
      column-gap: 28px;
      align-items: start;
      max-width: 740px;
      width: 100%;
      margin: 0 auto;
    }
    .hero {
      --hero-height: 185px;
      margin-top: 0;
      position: sticky;
      top: 4px;
    }
    .hero h2 {
      margin: 12px 0 4px;
      font-size: 17px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .top.floating .search-pill.active-search {
      animation: none;
    }
  }
  .settings-btn {
    position: relative;
  }
  .settings-btn .sync-dot {
    position: absolute;
    top: 8px;
    right: 8px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    pointer-events: none;
  }
  .settings-btn .sync-dot.danger {
    background: var(--danger);
  }
</style>
