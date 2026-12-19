<script lang="ts" module>
  let remembered = { searching: false, query: "", scrollTop: 0 };
</script>

<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import VndbLink from "../components/VndbLink.svelte";
  import DetailSaveRow from "../components/DetailSaveRow.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import LibraryFilters from "../components/LibraryFilters.svelte";
  import LibraryCard from "../components/LibraryCard.svelte";
  import ResumeGame from "../components/ResumeGame.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import UpdateNotice from "../components/UpdateNotice.svelte";
  import AndroidStorageBanner from "../components/AndroidStorageBanner.svelte";
  import JitBanner from "../components/JitBanner.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import PhoneArrangeSheet from "../components/PhoneArrangeSheet.svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { lastPlayedGame, sortGames } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { cardDrag } from "../lib/card-drag";
  import { gridZoom } from "../lib/grid-zoom";
  import { fadeOnFilter, watchOverlap } from "../lib/reflow";
  import { activeSkin, prefs } from "../lib/prefs.svelte";
  import { trendBars } from "../lib/stats";
  import { bylineLabel, codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { device } from "../lib/device.svelte";
  import type { Codepage } from "../lib/host";
  import { LIBRARY_FILTERS, library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { Game, LibraryFilter } from "../lib/types";

  let { filter }: { filter: LibraryFilter } = $props();

  const floating = $derived(activeSkin().layout === "floating");
  let toolbar = $state<HTMLElement>();
  let overArt = $state(false);
  let tint = $state<number>();

  let searching = $state(remembered.searching);
  let query = $state(remembered.query);
  let searchInput = $state<HTMLInputElement | null>(null);
  let grid = $state<HTMLElement>();
  let scrollTop = remembered.scrollTop;
  /** The game whose detail page is open. */
  const focus = library.takeFocus();
  let openId = $state<string | null>(focus?.afterPlay && activeSkin().layout === "floating" ? null : focus?.id ?? null);
  /** Play the detail-page entrance only when opened from the grid, not when restored by a back transition. */
  let animateDetail = $state(false);
  let manageId = $state<string | null>(null);
  /** "已从游戏库移除" with undo, shown for a few seconds after a removal. */
  let undoToast = $state(false);

  $effect(() => {
    if (!undoToast) return;
    const timer = setTimeout(() => (undoToast = false), 5000);
    return () => clearTimeout(timer);
  });

  /** The order shown while a card is dragged. */
  let preview = $state<string[] | null>(null);
  const items = $derived(
    preview
      ? preview.flatMap((id) => library.get(id) ?? [])
      : sortGames(library.filtered(filter, searching ? query : ""), prefs.librarySort),
  );
  let arranging = $state(false);
  /** Read out after a card moved. */
  let moved = $state("");

  const size = new CardSize("cardPhone", 12, 56, 200);
  $effect(() => {
    size.scroller = grid;
  });
  const current = $derived<Game | undefined>(openId ? library.get(openId) : undefined);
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

  function permissionBlocked(game: Game): boolean {
    return androidStorage.blocked(game.path, game.offline);
  }

  function remove(game: Game) {
    void library.remove(game.id);
    removed();
  }

  function openDetail(id: string) {
    animateDetail = true;
    openId = id;
  }

  function closeDetail() {
    animateDetail = false;
    openId = null;
  }

  function removed(deletedFiles = false) {
    closeDetail();
    manageId = null;
    undoToast = !deletedFiles;
  }

  onMount(() => { if (grid) grid.scrollTop = scrollTop; });

  onDestroy(() => {
    remembered = { searching, query, scrollTop };
    // Keep the open game focused across sub-pages and layout changes.
    if (!library.focus && openId) library.focus = openId;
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
    const targetId = current?.id ?? items[0]?.id ?? null;
    if (!targetId) return;
    return spatialNav.onMore(() => {
      const focusedId =
        document.activeElement instanceof HTMLElement
          ? document.activeElement.closest<HTMLElement>(".card[data-id]")?.dataset.id
          : undefined;
      manageId = current?.id ?? focusedId ?? targetId;
      return true;
    });
  });
</script>

{#snippet searchField()}
  <label class="field" class:search-pill={floating} class:nav-capsule={floating}>
    <Icon name="search" size={floating ? 18 : 16} stroke={1.6} />
    <span class="sr">{t("搜索")}</span>
    <input type="search" placeholder={t("搜索标题或品牌")} bind:this={searchInput} bind:value={query}
      onkeydown={(event) => {
        if (event.key === "Escape" && !event.isComposing && !query) toggleSearch();
      }} />
  </label>
{/snippet}

{#snippet cancelSearch()}
  <button class="quiet" inert={!searching} onclick={toggleSearch}>{t("取消")}</button>
{/snippet}

{#snippet categories()}
  <div class="chips" role="group" aria-label={t("分类")}>
    {#each LIBRARY_FILTERS as c (c.filter)}
      <button
        class="chip"
        class:on={filter === c.filter}
        aria-pressed={filter === c.filter}
        onclick={() => nav.replace({ name: "library", filter: c.filter })}
      >
        {t(c.short)}{filter === c.filter ? ` ${items.length}` : ""}
      </button>
    {/each}
    {#if library.games.length > 0}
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
    <button class="icon-btn" aria-label={t("设置")} onclick={() => nav.go({ name: "settings" })}>
      <Icon name="sliders" size={20} stroke={1.5} />
    </button>
  </header>
  <JitBanner />
  <UpdateNotice />
  <AndroidStorageBanner />
  {@render categories()}
  <main class="empty">
    <div aria-hidden="true" class="stack">
      <div class="ghost-card" style="transform: rotate(-6deg) translateY(6px); opacity: .6"></div>
      <div class="ghost-card" style="width: 76px"></div>
      <div class="ghost-card" style="transform: rotate(6deg) translateY(6px); opacity: .6"></div>
    </div>
    <h2>{t("添加游戏文件夹")}</h2>
    <div class="empty-actions">
      <AddGameButton />
    </div>
  </main>
{:else}
  <header class="top" class:floating class:searching class:over-art={overArt} bind:this={toolbar} inert={!!current}>
    <h1 class:sr={floating}>{t("游戏库")}</h1>
    {#if floating && searching}
      {@render searchField()}
    {:else if floating}
      <button class="search-pill nav-capsule" aria-label={t("搜索")} onclick={toggleSearch}>
        <Icon name="search" size={18} stroke={1.6} />
        <span>{t("搜索")}</span>
      </button>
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
      <button class="icon-btn" aria-label={t("设置")} onclick={() => nav.go({ name: "settings" })}>
        <Icon name="sliders" size={20} stroke={1.5} />
      </button>
    </div>
    {#if floating}
      {@render cancelSearch()}
      <nav class="dock nav-capsule" aria-label={t("分类")}>
        <LibraryFilters {filter} onselect={(filter) => nav.replace({ name: "library", filter })} />
      </nav>
    {/if}
  </header>
  <JitBanner />
  <UpdateNotice />
  <AndroidStorageBanner />

  {#if searching && !floating}
    <div class="search">
      {@render searchField()}
      {@render cancelSearch()}
    </div>
  {:else if !floating}
    {@render categories()}
  {/if}

  <main class="grid-wrap" class:floating class:occluded={!!current && !floating} inert={!!current} bind:this={grid} onscroll={(event) => scrollTop = Math.max(0, event.currentTarget.scrollTop)}
    use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: (scale, at) => size.pinch(scale, at), onend: () => size.pinchEnd() }}>
    {#if items.length === 0}
      <div class="none">{t("没有匹配的游戏")}</div>
    {/if}
    <span class="sr" aria-live="polite">{moved}</span>
    <div
      class="grid"
      style:grid-template-columns={size.template}
      style:--cover-height={size.height}
      bind:this={size.grid}
      use:fadeOnFilter={floating ? filter : null}
      bind:clientWidth={size.width}
      use:cardDrag={{
        movable: !(searching && query.trim()),
        onhold: device.touch ? (id) => (manageId = id) : null,
        onpreview: (ids) => (preview = ids),
        onmove: (ids, id) => {
          library.move(ids, id);
          moved = t("已移到第 {0} 位", ids.indexOf(id) + 1);
        },
      }}
    >
      {#each items as game (game.id)}
        <LibraryCard {game} {size} phone blocked={permissionBlocked(game)} onclick={() => openDetail(game.id)} />
      {/each}
    </div>
  </main>
  {#if resume}
    <ResumeGame phone game={resume} visible={!searching && !current && !undoToast}
      now={library.now} onexpand={(game) => openDetail(game.id)} />
  {/if}
{/if}

{#if current}
  {@const game = current}
  {@const blocked = permissionBlocked(game)}
  <div class="page" class:floating class:cover-wash={!floating} style:--cover-hue={tint}
    class:animate={animateDetail} role="dialog" aria-label={t("游戏详情")}>
    <div class="page-body">
      <div class="back">
        <button class="icon-btn" onclick={closeDetail} aria-label={t("返回游戏库")}>
          <Icon name="chevron-left" size={22} stroke={1.6} />
        </button>
      </div>
      <div class="detail-grid" class:cover-wash={floating} class:theme-panel={floating}>
      <div class="hero">
        <Cover {game} hero ontint={(hue) => { tint = hue; }}>
          {#snippet children({ hidden })}
            {#if hidden}
              <button class="reveal" onclick={() => (library.revealed[game.id] = true)} aria-label={t("显示封面")}>
                <Icon name="eye" size={14} stroke={1.5} /><span>{t("显示")}</span>
              </button>
            {:else if game.nsfw && library.revealed[game.id]}
              <button class="rehide" onclick={() => (library.revealed[game.id] = false)} aria-label={t("重新遮挡封面")}>
                <Icon name="eye-off" stroke={1.5} />
              </button>
            {/if}
          {/snippet}
        </Cover>
        <h2 lang="ja">{game.title}</h2>
        {#if bylineLabel(game.brand, game.year)}<div class="byline" lang="ja">{bylineLabel(game.brand, game.year)}</div>{/if}
      </div>

      <div class="detail-col">
      {#if game.offline || blocked}
        <div class="notice phone-notice" role="status">
          <Icon name={blocked ? "shield" : game.offline === "disk" ? "disk" : "folder-question"} />
          <div style="min-width: 0">
            <div style="font-weight: 500">{blocked ? t("需要文件访问权限") : game.offline === "disk" ? t("所在磁盘未连接") : t("找不到文件夹")}</div>
            <div class="mono" style="margin-top: 2px">{game.path}</div>
          </div>
        </div>
      {/if}

      <div class="game-actions" class:tight={Boolean(game.offline || blocked)}>
        {#if blocked}
          <button class="primary" data-pad-default disabled={androidStorage.busy} onclick={() => void androidStorage.request()}>
            <span>{t("去授权")}</span>
            <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 4h6v6M12 4l-7.5 7.5"></path></svg>
          </button>
        {:else if game.offline === "missing"}
          <button class="primary" data-pad-default disabled={library.relocating === game.id} onclick={() => void library.relocate(game.id)}>
            <Icon name="folder" size={16} stroke={1.5} />
            <span>{library.relocating === game.id && library.relocateStatus ? library.relocateStatus : t("重新定位…")}</span>
          </button>
        {:else}
          <button
            class="primary"
            data-pad-default
            aria-disabled={game.offline === "disk" ? "true" : undefined}
            onclick={() => game.offline === null && nav.go({ name: "launch", gameId: game.id })}
          >
            <Icon name="play" size={15} />
            <span>{game.lastPlayed === null ? t("开始游戏") : t("继续游戏")}</span>
          </button>
        {/if}
        <button
          class="ghost fav"
          class:on={game.favorite}
          aria-label={t("收藏")}
          aria-pressed={game.favorite}
          onclick={() => void library.toggleFavorite(game.id)}
        >
          <svg width="18" height="18" viewBox="0 0 16 16" fill={game.favorite ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.7 3.9L8 11l-3.4 1.9.7-3.9L2.4 6.3l3.9-.5z"></path></svg>
        </button>
        <button
          class="ghost"
          aria-label={t("此游戏的设置")}
          onclick={() => { library.focus = game.id; nav.go({ name: "game-settings", gameId: game.id }); }}
        >
          <Icon name="sliders" size={18} />
        </button>
        <button class="ghost" aria-label={t("更多操作")} aria-haspopup="dialog" onclick={() => (manageId = game.id)}>
          <Icon name="more" size={18} />
        </button>
      </div>
      {#if game.offline === "missing" && !blocked}
        <button class="quiet remove" onclick={() => remove(game)}>{t("从游戏库移除")}</button>
      {/if}

      <dl class="meta">
        <dt>{t("上次游玩")}</dt><dd>{lastPlayedLabel(game.lastPlayed, library.now)}</dd>
        <dt>{t("累计时长")}</dt><dd>{playTimeLabel(game.playMinutes)}</dd>
        <DetailSaveRow gameId={game.id} />
        <dt>VNDB</dt><dd><VndbLink {game} /></dd>
        <dt>{t("编码")}</dt>
        <dd>
          <label class="cp" title={t("游戏文字的编码；乱码时换一种试试")}>
            <span>{codepageLabel(game.codepage)}</span>
            <Icon name="chevron-down" size={12} stroke={1.6} />
            <select
              aria-label={t("编码")}
              value={String(game.codepage)}
              onchange={(e) => void library.setRun(game.id, { codepage: Number(e.currentTarget.value) as Codepage })}
            >
              <option value="932">{t("日文")}</option>
              <option value="936">{t("简体中文")}</option>
              <option value="950">{t("繁体中文")}</option>
            </select>
          </label>
        </dd>
      </dl>
      <div class="quick-links">
        <button class="quick-link" onclick={() => { library.focus = game.id; nav.go({ name: "game-files", gameId: game.id }); }}>
          <Icon name="folder" size={15} />
          <span>{t("游戏文件")}</span>
        </button>
        <button class="quick-link" onclick={() => { library.focus = game.id; nav.go({ name: "game-run", gameId: game.id }); }}>
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 3.2L12.5 8l-8 4.8z"></path></svg>
          <span>{t("运行其他文件")}</span>
        </button>
      </div>
      {#if game.lastPlayed !== null}
        <div class="trend-wrap">
          <div class="trend-head"><span>{t("近 30 天")}</span><span>{game.sessions30} {t("次")}</span></div>
          <div class="trend" role="img" aria-label={t("近 30 天每日游玩时长")}>
            {#each trendBars(game.daily, 38) as day, i (i)}
              <span class="tb" class:on={day.on} style="height: {day.h}px"></span>
            {/each}
          </div>
        </div>
      {/if}
      </div>
      </div>
    </div>
  </div>
{/if}

{#if managed}
  <PhoneManageSheet game={managed} returnTo={current?.id ?? null} inDetail={current !== null} onclose={() => (manageId = null)} onremoved={removed} />
{/if}

{#if arranging}
  <PhoneArrangeSheet choices={size.choices} columns={size.columns} oncolumns={(n) => size.set(n)} onclose={() => (arranging = false)} />
{/if}

{#if undoToast}
  <div class="toast" role="status">
    <span style="flex: 1">{t("已从游戏库移除")}</span>
    <button onclick={() => { void library.undoRemove(); undoToast = false; }}>{t("撤销")}</button>
  </div>
{/if}

<style>
  .tools { display: contents; }
  .top.floating {
    position: relative;
    z-index: 3;
    display: grid;
    /* Four 44px targets plus the capsule inset on both sides. */
    --tools-width: calc(4 * 44px + 10px);
    grid-template-columns: minmax(0, 1fr) minmax(min-content, var(--tools-width));
    gap: 12px;
    padding: calc(var(--safe-top) + 12px) calc(var(--safe-right) + 16px) 0 calc(var(--safe-left) + 16px);
  }
  .top.floating.searching {
    grid-template-columns: minmax(0, 1fr) minmax(min-content, 46px);
  }
  .top.floating .search-pill {
    grid-area: 1 / 1;
    position: relative;
    z-index: 1;
    --nav-inset: 5px;
    min-width: 0;
    height: 54px;
    padding-inline: clamp(12px, 4vw, 16px);
    align-items: center;
    gap: 9px;
    color: var(--fg2);
    font-size: 15px;
    cursor: text;
  }
  .search-pill input { font-size: 16px; }
  @media (max-width: 350px) {
    .top.floating button.search-pill { padding-inline: 6px; justify-content: center; gap: 6px; }
  }
  @media (max-width: 319px) {
    button.search-pill span { display: none; }
  }
  .search-pill:focus-within { outline: 2px solid var(--accent); }
  .top.floating .quiet {
    grid-area: 1 / 2;
    justify-self: end;
    white-space: nowrap;
    padding: 12px 8px;
    font-size: 15px;
  }
  .top.floating .tools {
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
    .top.floating { transition: grid-template-columns .28s cubic-bezier(.32, 0, .2, 1); }
    .top.floating :is(.tools, .quiet) {
      transition: opacity .15s ease-out .12s, transform .18s ease-out .1s, visibility 0s .1s;
    }
    .top.floating :is(.tools, .quiet)[inert] {
      transition: opacity .1s ease-in, transform .12s ease-in, visibility 0s .12s;
    }
  }
  .floating .tools :global(.add-game > button) {
    width: 44px;
    height: 44px;
    border-radius: 50%;
    color: var(--fg);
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
  .grid-wrap.floating { padding: 10px 16px calc(var(--safe-bottom) + 106px); }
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
    .dock { transition: translate .22s ease-out; }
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
  .chip {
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
  }
  .chip.on {
    background: var(--fg);
    color: var(--bg);
    font-weight: 500;
  }
  .chip.arrange {
    gap: 4px;
    margin-left: auto;
    padding-right: 10px;
    background: none;
    color: var(--fg2);
  }
  .chip:focus-visible {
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
  .grid {
    grid-auto-flow: row dense;
    position: relative;
    display: grid;
    column-gap: 12px;
    row-gap: 14px;
  }
  .none {
    padding: 48px 0;
    text-align: center;
    font-size: 14px;
    color: var(--fg3);
  }
  .empty {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    padding: 0 24px calc(var(--safe-bottom) + 96px);
  }
  .stack {
    display: flex;
    align-items: flex-end;
    gap: 10px;
    margin-bottom: 32px;
  }
  .ghost-card {
    width: 64px;
    aspect-ratio: 5 / 7;
    border-radius: 7px;
    background: var(--field);
    border: 1px solid var(--line);
  }
  .empty h2 {
    margin: 0;
    font-size: 24px;
    line-height: 1.3;
    font-weight: 600;
  }
  .empty-actions {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    margin-top: 28px;
  }

  .page {
    position: absolute;
    inset: 0;
    z-index: 5;
    overflow: hidden;
  }
  .page.animate {
    animation: in 0.24s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  @keyframes in {
    from {
      transform: translateX(24px);
      opacity: 0;
    }
    to {
      transform: none;
      opacity: 1;
    }
  }
  .page.floating {
    background-color: var(--bg);
    background-color: var(--glass-fill);
    -webkit-backdrop-filter: var(--glass-blur);
    backdrop-filter: var(--glass-blur);
  }
  .page.floating.animate { animation-name: rise; animation-duration: .32s; }
  @keyframes rise { from { transform: translateY(18%); opacity: 0; } }
  .floating .detail-grid { padding: 20px; box-sizing: border-box; }
  .floating .page-body, .grid-wrap.floating { scrollbar-width: none; }
  .back { display: flex; margin-left: -12px; }
  .floating .back { margin-left: 2px; }
  .floating .back .icon-btn { background: var(--panel); box-shadow: var(--shadow); }
  @media (min-height: 541px), (max-width: 539px) {
    .floating .page-body { padding-inline: 12px; }
    .floating .detail-grid { margin-top: 22vh; }
    .floating .hero { --hero-height: min(38vh, 320px); margin-top: max(-18vh, -156px); }
    .floating .hero h2 { overflow-wrap: anywhere; }
    .floating .game-actions { margin-top: 18px; }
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
  .reveal {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    display: flex;
    align-items: center;
    gap: 6px;
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    background: rgba(20, 20, 20, 0.74);
    color: #fff;
    font-size: 13px;
    white-space: nowrap;
    cursor: pointer;
  }
  .rehide {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    right: 8px;
    top: 8px;
    width: 32px;
    height: 32px;
    display: grid;
    place-items: center;
    border-radius: 16px;
    background: rgba(20, 20, 20, 0.66);
    color: #fff;
    cursor: pointer;
  }
  .reveal:focus-visible,
  .rehide:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .phone-notice {
    margin-top: 22px;
    border-radius: 14px;
    font-size: 14px;
    line-height: 20px;
  }
  .detail-grid,
  .detail-col {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  .game-actions { margin-top: 26px; }
  .game-actions.tight {
    margin-top: 12px;
  }
  .trend-wrap {
    margin-top: 22px;
  }
  .primary {
    height: 48px;
    border-radius: 24px;
    font-size: 15px;
  }
  .ghost {
    flex: 0 0 auto;
    width: 46px;
    height: 48px;
    border-radius: 24px;
  }
  .quick-links {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    margin-top: 18px;
  }
  .quick-link {
    all: unset;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 40px;
    padding: 0 12px;
    border-radius: 12px;
    background: var(--field);
    color: var(--fg2);
    font-size: 13.5px;
    white-space: nowrap;
    cursor: pointer;
  }
  .quick-link:active {
    background: var(--sel);
    color: var(--fg);
  }
  .cp {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin: -3px -6px -3px 0;
    padding: 3px 6px 3px 8px;
    border-radius: 6px;
    color: var(--fg);
    cursor: pointer;
  }
  .cp :global(svg) {
    color: var(--fg3);
  }
  .cp select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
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
  .meta {
    display: grid;
    grid-template-columns: auto 1fr;
    column-gap: 20px;
    row-gap: 12px;
    margin: 26px 0 0;
    font-size: 14px;
  }
  .meta dt {
    color: var(--fg3);
  }
  .meta dd {
    margin: 0;
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  .trend-head {
    display: flex;
    justify-content: space-between;
    font-size: 12px;
    color: var(--fg3);
    margin-bottom: 8px;
  }
  .trend {
    display: flex;
    align-items: flex-end;
    gap: 2px;
    height: 40px;
    border-bottom: 1px solid var(--line);
  }
  .tb {
    flex: 1;
    min-width: 0;
    border-radius: 2px 2px 0 0;
    background: var(--line);
  }
  .tb.on {
    background: var(--chart);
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
    animation: fade 0.2s ease-out;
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
    .game-actions {
      margin-top: 0;
    }
    .primary {
      height: 42px;
      border-radius: 21px;
      font-size: 14px;
    }
    .ghost {
      width: 42px;
      height: 42px;
      border-radius: 21px;
    }
    .meta {
      margin-top: 16px;
      row-gap: 9px;
      font-size: 13.5px;
    }
    .quick-links {
      margin-top: 14px;
    }
    .quick-link {
      height: 36px;
      font-size: 13px;
    }
    .trend-wrap {
      margin-top: 16px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .page.floating.animate, .page.animate,
    .toast {
      animation: none;
    }
  }
</style>
