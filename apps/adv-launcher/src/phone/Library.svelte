<script lang="ts" module>
  let remembered = { searching: false, query: "", scrollTop: 0 };
</script>

<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import VndbLink from "../components/VndbLink.svelte";
  import DetailSaveRow from "../components/DetailSaveRow.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import UpdateNotice from "../components/UpdateNotice.svelte";
  import AndroidStorageBanner from "../components/AndroidStorageBanner.svelte";
  import JitBanner from "../components/JitBanner.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import PhoneArrangeSheet from "../components/PhoneArrangeSheet.svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { sortGames } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { cardDrag } from "../lib/card-drag";
  import { gridZoom } from "../lib/grid-zoom";
  import { prefs } from "../lib/prefs.svelte";
  import { trendBars } from "../lib/stats";
  import { bylineLabel, codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { device } from "../lib/device.svelte";
  import type { Codepage } from "../lib/host";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { Game, LibraryFilter } from "../lib/types";

  let { filter }: { filter: LibraryFilter } = $props();

  const chips: { filter: LibraryFilter; label: string }[] = [
    { filter: "all", label: t("全部") },
    { filter: "recent", label: t("最近") },
    { filter: "favorite", label: t("收藏") },
    { filter: "unstarted", label: t("未开始") },
  ];

  let searching = $state(remembered.searching);
  let query = $state(remembered.query);
  let searchInput = $state<HTMLInputElement | null>(null);
  let grid = $state<HTMLElement>();
  let scrollTop = remembered.scrollTop;
  /** The game whose detail page is open. */
  let openId = $state<string | null>(library.takeFocus());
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


  function toggleSearch() {
    searching = !searching;
    query = "";
    if (searching) queueMicrotask(() => searchInput?.focus());
  }

  function permissionBlocked(game: Game): boolean {
    return androidStorage.blocked(game.path, game.offline);
  }

  function offlineLabel(game: Game): string {
    return game.offline === "disk" ? t("未连接") : permissionBlocked(game) ? t("无权限") : t("找不到");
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

{#snippet categories()}
  <div class="chips" role="group" aria-label={t("分类")}>
    {#each chips as c (c.filter)}
      <button
        class="chip"
        class:on={filter === c.filter}
        aria-pressed={filter === c.filter}
        onclick={() => nav.replace({ name: "library", filter: c.filter })}
      >
        {c.label}{filter === c.filter ? ` ${items.length}` : ""}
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
  <header class="top">
    <h1>{t("游戏库")}</h1>
    <button class="icon-btn" aria-label={t("搜索")} aria-pressed={searching} onclick={toggleSearch}>
      <Icon name="search" size={20} stroke={1.5} />
    </button>
    <button class="icon-btn" aria-label={t("游玩统计")} onclick={() => nav.go({ name: "stats" })}>
      <Icon name="chart" size={20} stroke={1.5} />
    </button>
    <AddGameButton compact />
    <button class="icon-btn" aria-label={t("设置")} onclick={() => nav.go({ name: "settings" })}>
      <Icon name="sliders" size={20} stroke={1.5} />
    </button>
  </header>
  <JitBanner />
  <UpdateNotice />
  <AndroidStorageBanner />

  {#if searching}
    <div class="search">
      <label class="field">
        <Icon name="search" size={16} stroke={1.5} />
        <span class="sr">{t("搜索")}</span>
        <input type="search" placeholder={t("搜索标题或品牌")} bind:this={searchInput} bind:value={query} />
      </label>
      <button class="quiet" onclick={toggleSearch}>{t("取消")}</button>
    </div>
  {:else}
    {@render categories()}
  {/if}

  <main class="grid-wrap" class:occluded={!!current} bind:this={grid} onscroll={(event) => (scrollTop = event.currentTarget.scrollTop)}
    use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: (scale, at) => size.pinch(scale, at), onend: () => size.pinchEnd() }}>
    {#if items.length === 0}
      <div class="none">{t("没有匹配的游戏")}</div>
    {/if}
    <span class="sr" aria-live="polite">{moved}</span>
    <div
      class="grid"
      style:grid-template-columns={size.template}
      bind:this={size.grid}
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
        {@const blocked = permissionBlocked(game)}
        <button
          class="card"
          data-id={game.id}
          class:gone={game.offline !== null || blocked}
          onclick={() => openDetail(game.id)}
          aria-label={game.offline === "disk"
            ? `${game.title}，${t("磁盘未连接")}`
            : blocked
              ? `${game.title}，${t("需要文件访问权限")}`
              : game.offline
                ? `${game.title}，${t("找不到文件夹")}`
                : game.title}
        >
          <Cover {game} style="border-radius: 5px">
            {#snippet children({ hidden })}
              {#if hidden}<span class="veil">{t("已遮挡")}</span>{/if}
              {#if game.offline || blocked}
                <span class="badge" aria-hidden="true">
                  <Icon name={blocked ? "shield" : "unlink"} size={10} stroke={1.6} />
                  <span>{offlineLabel(game)}</span>
                </span>
              {/if}
            {/snippet}
          </Cover>
          <span class="names">
            <span class="ttl" lang="ja">{game.title}</span>
          </span>
        </button>
      {/each}
    </div>
  </main>
{/if}

{#if current}
  {@const game = current}
  {@const blocked = permissionBlocked(game)}
  <div class="page" class:animate={animateDetail} role="dialog" aria-label={t("游戏详情")}>
    <div class="pbd {game.cover}" style:background-size="cover" style:background-position="center" style:background-image={game.coverUrl ? `url("${game.coverUrl}")` : undefined} aria-hidden="true"></div>
    <div class="pscrim" aria-hidden="true"></div>
    <div class="page-body">
      <div style="display: flex; margin-left: -12px">
        <button class="icon-btn" onclick={closeDetail} aria-label={t("返回游戏库")}>
          <Icon name="chevron-left" size={22} stroke={1.6} />
        </button>
      </div>
      <div class="detail-grid">
      <div class="hero">
        <Cover {game} style="width: var(--hero-cover, 160px); border-radius: 8px; box-shadow: 0 20px 44px rgba(0,0,0,.28), 0 0 0 1px var(--line)">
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

      <div class="actions" class:tight={Boolean(game.offline || blocked)}>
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
        <dt>{t("游戏资料")}</dt><dd><VndbLink {game} /></dd>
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
  .card {
    all: unset;
    -webkit-touch-callout: none;
    user-select: none;
    position: relative;
    display: flex;
    flex-direction: column;
    gap: 6px;
    min-width: 0;
    cursor: pointer;
    transition: scale 0.2s cubic-bezier(0.2, 0.8, 0.2, 1), opacity 0.2s ease;
  }
  /* Arranging (card-drag.ts): the held card rises above the others. */
  .card:global(.lifted),
  .card:global(.dragging),
  .card:global(.settling) {
    z-index: 3;
  }
  .grid .card:global(.lifted),
  .grid .card:global(.dragging) {
    scale: 1.06;
    opacity: 1;
  }
  .card:global(.lifted) :global(.cv),
  .card:global(.dragging) :global(.cv) {
    box-shadow: 0 0 0 1px var(--line), 0 14px 30px rgba(0, 0, 0, 0.3);
  }
  .card:focus-visible :global(.cv) {
    outline: 2px solid var(--accent);
    outline-offset: 3px;
  }
  /*
   * A pinch (pinch-layout.ts) scales the cards whole: the titles and the labels
   * on the covers fade while it lasts and come back at their size once it rests.
   * The blur of a hidden cover is on the art and stays.
   */
  .card > :not(:first-child),
  .veil,
  .badge {
    transition: opacity 0.18s ease;
  }
  .grid:global(.pinching) .card > :not(:first-child),
  .grid:global(.pinching) .veil,
  .grid:global(.pinching) .badge {
    opacity: 0;
    transition-duration: 0.08s;
  }
  .names {
    /* Even height so rows stay uniform while keeping .ttl free of min-height. */
    min-height: 3em;
    font-size: 12px;
    line-height: 1.5;
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  .ttl {
    flex: 0 0 auto;
    max-height: 3em;
    color: var(--fg);
    display: -webkit-box;
    line-clamp: 2;
    -webkit-line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
    text-overflow: ellipsis;
    word-break: break-word;
  }
  .card.gone .ttl {
    color: var(--fg3);
  }
  .veil {
    position: absolute;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    padding: 3px 8px;
    border-radius: 999px;
    background: rgba(20, 20, 20, 0.55);
    color: #fff;
    font-size: 10px;
    white-space: nowrap;
  }
  .badge {
    position: absolute;
    left: 5px;
    bottom: 5px;
    display: flex;
    align-items: center;
    gap: 3px;
    padding: 2px 7px 2px 5px;
    border-radius: 999px;
    background: rgba(20, 20, 20, 0.66);
    color: #fff;
    font-size: 10px;
    line-height: 14px;
    white-space: nowrap;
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
    background: var(--bg);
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
  /* Quarter-scale blur scaled up on the GPU matches the 60px ambient glow at ~1/64 the raster cost. */
  .pbd {
    position: absolute;
    left: 50%;
    top: -15%;
    width: 40%;
    height: 140px;
    transform: translateX(-50%) scale(4);
    transform-origin: top center;
    filter: blur(15px) saturate(1.2);
    opacity: 0.8;
    pointer-events: none;
  }
  .pscrim {
    position: absolute;
    inset: 0;
    background: linear-gradient(180deg, rgba(244, 244, 242, 0.2) 0%, rgba(244, 244, 242, 0.7) 34%, #f4f4f2 58%);
  }
  :global([data-theme="dark"]) .pscrim {
    background: linear-gradient(180deg, rgba(20, 20, 21, 0.15) 0%, rgba(20, 20, 21, 0.7) 34%, #141415 58%);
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
  .actions {
    display: flex;
    gap: 8px;
    margin-top: 26px;
  }
  .actions.tight {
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
  .actions .primary {
    flex: 1;
    min-width: 0;
  }
  .ghost {
    flex: 0 0 auto;
    width: 46px;
    height: 48px;
    border-radius: 24px;
  }
  .ghost.fav.on {
    color: var(--accent);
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
      --hero-cover: 132px;
      margin-top: 0;
      position: sticky;
      top: 4px;
    }
    .hero h2 {
      margin: 12px 0 4px;
      font-size: 17px;
    }
    .actions {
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
    .page.animate,
    .toast {
      animation: none;
    }
  }
</style>
