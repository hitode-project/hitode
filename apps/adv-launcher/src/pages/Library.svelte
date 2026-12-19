<script lang="ts" module>
  let rememberedScroll: { id: string | null; top: number } = { id: null, top: 0 };
</script>

<script lang="ts">
  import { flushSync, onDestroy, onMount } from "svelte";
  import ResumeGame from "../components/ResumeGame.svelte";
  import { MediaQuery } from "svelte/reactivity";
  import { fadeOnFilter, resize, watchOverlap } from "../lib/reflow";
  import VndbLink from "../components/VndbLink.svelte";
  import DetailSaveRow from "../components/DetailSaveRow.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import LibraryCard from "../components/LibraryCard.svelte";
  import Cover from "../components/Cover.svelte";
  import EmptyLibrary from "../components/EmptyLibrary.svelte";
  import Icon from "../components/Icon.svelte";
  import { gameStorage, type GameCopy } from "../lib/game-storage.svelte";
  import ManageMenu from "../components/ManageMenu.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import Vndb from "../components/Vndb.svelte";
  import EditTitle from "../components/EditTitle.svelte";
  import GridSize from "../components/GridSize.svelte";
  import { lastPlayedGame, sortGames, type LibrarySort } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { adjacentCard, cardDrag } from "../lib/card-drag";
  import { gridZoom } from "../lib/grid-zoom";
  import { activeSkin, prefs, savePrefs } from "../lib/prefs.svelte";
  import { trendBars } from "../lib/stats";
  import { bylineLabel, codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { LIBRARY_FILTERS, library } from "../lib/library.svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { device } from "../lib/device.svelte";
  import { canReveal, reveal, revealLabel } from "../lib/reveal";
  import type { Codepage } from "../lib/host";
  import type { Game, LibraryFilter } from "../lib/types";

  let { filter }: { filter: LibraryFilter } = $props();

  const sorts: { value: LibrarySort; label: string }[] = [
    { value: "recent", label: t("最近游玩") },
    { value: "custom", label: t("自定义") },
    { value: "title", label: t("标题") },
    { value: "brand", label: t("品牌") },
    { value: "year", label: t("发行年份") },
  ];

  let query = $state("");
  let searchInput = $state<HTMLInputElement | null>(null);
  const focus = library.takeFocus();
  let selectedId = $state<string | null>(focus?.id ?? (activeSkin().layout === "split" ? rememberedScroll.id : null));
  /** The detail panel is a sheet over the grid on narrow windows. */
  let sheet = $state(!!focus && !focus.afterPlay);
  /** The "更多操作" menu or a dialog it opens. */
  let popup = $state<"none" | "menu" | "vndb" | "rename">("none");
  let moreButton = $state<HTMLButtonElement | null>(null);
  let contextMenu = $state<{ gameId: string; x: number; y: number } | null>(null);
  const contextGame = $derived(contextMenu ? library.get(contextMenu.gameId) : undefined);
  let manageId = $state<string | null>(null);
  const managed = $derived(manageId ? library.get(manageId) : undefined);
  let undoToast = $state<{ id: string; title: string; key: number } | null>(null);
  let undoHover = $state(false);
  let undoing = $state(false);
  let toastSeq = 0;

  $effect(() => {
    if (!undoToast || undoHover) return;
    void undoToast.key;
    const timer = setTimeout(() => (undoToast = null), 6000);
    return () => clearTimeout(timer);
  });

  /** The order shown while a card is dragged. */
  let preview = $state<string[] | null>(null);
  const items = $derived(
    preview
      ? preview.flatMap((id) => library.get(id) ?? [])
      : sortGames(library.filtered(filter, query), prefs.librarySort),
  );
  /** Read out after a card moved. */
  let moved = $state("");

  const floating = $derived(activeSkin().layout === "floating");
  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");
  const narrow = new MediaQuery("(max-width: 1100px)");
  const size = new CardSize("cardWide", activeSkin().gridGap, 96, 260);
  let collapsed = $state(!focus || focus.afterPlay);
  let compactId = $state<string | null>(focus?.afterPlay ? focus.id : null);
  let dismissed = $state(false);
  const compactGame = $derived((compactId && library.get(compactId)) || lastPlayedGame(library.games));
  let tint = $state<number>();
  let detailBody = $state<HTMLElement>();
  let toolbar = $state<HTMLElement>();
  let closeButton = $state<HTMLButtonElement>();
  let toolbarOverArt = $state(false);
  let closeOverArt = $state(false);
  const minimized = $derived(floating && collapsed && !narrow.current);

  const showCompact = $derived(floating && !dismissed && (narrow.current ? !sheet : minimized));

  const current = $derived<Game | undefined>(
    items.find((g) => g.id === (selectedId ?? (showCompact ? compactGame?.id : null))) ?? items[0],
  );

  $effect(() => {
    if (floating && toolbar && size.scroller && size.grid) {
      return watchOverlap(toolbar, size.scroller, size.grid, (over) => { toolbarOverArt = over; });
    }
  });
  $effect(() => {
    const hero = detailBody?.querySelector(".hero");
    if (floating && closeButton && detailBody && hero) {
      return watchOverlap(closeButton, detailBody, hero, (over) => { closeOverArt = over; });
    }
  });

  function expandCompact(game: Game) {
    if (!items.some((item) => item.id === game.id)) {
      query = "";
      if (filter !== "all") nav.home("all");
    }
    pick(game);
  }

  // Reuse the zoom animation and its scroll anchor when the detail column changes width.
  function collapse(value: boolean, anchorId = current?.id) {
    if (!floating || narrow.current || collapsed === value) return;
    const { grid, scroller } = size;
    if (!grid || !scroller) return;
    const rect = anchorId
      ? grid.querySelector(`.card[data-id="${CSS.escape(anchorId)}"]`)?.getBoundingClientRect()
      : undefined;
    const point = rect && { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
    void resize(grid, scroller, () => {
      flushSync(() => { collapsed = value; });
      size.width = grid.clientWidth;
    }, point);
  }

  function setSort(sort: LibrarySort) {
    prefs.librarySort = sort;
    savePrefs();
  }

  function pick(game: Game) {
    selectedId = game.id;
    sheet = true;
    collapse(false, game.id);
    popup = "none";
    contextMenu = null;
    if (spatialNav.active) {
      queueMicrotask(() => {
        document.querySelector<HTMLElement>("aside.detail [data-pad-default]")?.focus({ preventScroll: true });
      });
    }
  }

  function openContextMenu(event: MouseEvent, game: Game) {
    if (device.touch) return;
    event.preventDefault();
    selectedId = game.id;
    popup = "none";
    contextMenu = { gameId: game.id, x: event.clientX, y: event.clientY };
  }

  function closeSheet() {
    if (showCompact && compactGame) {
      dismissed = true;
      return;
    }
    if (floating && current && (narrow.current ? sheet : !collapsed)) {
      compactId = current.id;
      dismissed = false;
    }
    collapse(true);
    sheet = false;
    popup = "none";
    contextMenu = null;
  }

  function closePopup() {
    popup = "none";
    moreButton?.focus();
  }

  async function remove(game: Game, copy: GameCopy | null = null) {
    const index = items.findIndex((g) => g.id === game.id);
    const nextId = (items[index + 1] ?? items[index - 1])?.id ?? null;
    await gameStorage.removeGame(game.id, copy);
    if (selectedId === game.id) selectedId = nextId;
    popup = "none";
    undoToast = copy ? null : { id: game.id, title: game.title, key: ++toastSeq };
  }

  async function undoRemoval() {
    if (!undoToast || undoing) return;
    const restoredId = undoToast.id;
    undoing = true;
    try {
      await library.undoRemove();
      selectedId = restoredId;
      undoToast = null;
    } finally {
      undoing = false;
    }
  }

  function permissionBlocked(game: Game): boolean {
    return androidStorage.blocked(game.path, game.offline);
  }

  function offlineLabel(game: Game): string {
    return game.offline === "disk" ? t("未连接") : permissionBlocked(game) ? t("无权限") : t("找不到");
  }


  // The back gesture (Android) closes the menu or dialog, then the detail sheet.
  const canDismissLibrary = $derived(
    popup !== "none" || contextMenu !== null || (showCompact && !!compactGame) ||
    (narrow.current ? sheet : floating && !collapsed && !!current),
  );
  $effect(() => {
    if (!canDismissLibrary) return;
    return nav.onBack(() => {
      if (contextMenu) contextMenu = null;
      else if (popup !== "none") popup = "none";
      else closeSheet();
      return true;
    });
  });

  // Controller Y opens or closes the "更多操作" menu for the selected game.
  $effect(() => {
    if (!current || contextMenu || manageId || popup === "vndb" || popup === "rename") return;
    return spatialNav.onMore(() => {
      if (current && (minimized || (narrow.current && !sheet))) pick(current);
      popup = popup === "menu" ? "none" : "menu";
      return true;
    });
  });

  $effect(() => {
    void current?.id;
    if (detailBody) detailBody.scrollTop = 0;
  });

  onMount(() => {
    if (size.scroller && (selectedId ? rememberedScroll.id === selectedId : !floating)) {
      size.scroller.scrollTop = rememberedScroll.top;
    }
  });

  // Only forward focus across a device change. Explicit destinations set it themselves.
  onDestroy(() => {
    const id = device.phone ? selectedId : (selectedId ?? current?.id ?? null);
    rememberedScroll = { id, top: size.scroller?.scrollTop ?? 0 };
    if (!library.focus && id && device.phone && !minimized) library.focus = id;
  });

  /** A press outside the menu and its button closes the menu. */
  function onpointerdown(event: PointerEvent) {
    if (popup === "menu" && !(event.target instanceof Element && event.target.closest(".more"))) popup = "none";
    if (contextMenu && !(event.target instanceof Element && event.target.closest(".context-wrap"))) contextMenu = null;
  }

  function dismissOnBlank(event: MouseEvent) {
    if (!floating || popup !== "none" || contextMenu) return;
    const target = event.target;
    if (target === size.grid || target === size.scroller ||
      (target instanceof Element && target.matches(".collection > header, .grid-wrap > .none"))) closeSheet();
  }

  function isEditableTarget(target: EventTarget | null): boolean {
    return target instanceof HTMLElement && (
      target.tagName === "INPUT" ||
      target.tagName === "TEXTAREA" ||
      target.tagName === "SELECT" ||
      target.isContentEditable
    );
  }

  function scrollCardIntoView(id: string) {
    const el = size.grid?.querySelector<HTMLElement>(`.card[data-id="${CSS.escape(id)}"]`);
    el?.scrollIntoView({ block: "nearest", behavior: "smooth" });
    el?.focus({ preventScroll: true });
  }

  function onkeydown(event: KeyboardEvent) {
    if (event.key === "Escape") {
      if (contextMenu) {
        event.preventDefault();
        contextMenu = null;
        return;
      }
      if (document.activeElement === searchInput) {
        event.preventDefault();
        if (query) query = "";
        searchInput?.blur();
        return;
      }
      // The menu and its dialogs handle their own Escape.
      if (!event.defaultPrevented && popup === "none" && !manageId &&
        !document.querySelector(".add-game [aria-expanded=true]")) closeSheet();
      return;
    }

    if (popup !== "none" || contextMenu) return;

    if ((event.metaKey || event.ctrlKey) && !event.altKey) {
      if (event.key.toLowerCase() === "z" && !event.shiftKey && undoToast && !isEditableTarget(event.target)) {
        event.preventDefault();
        void undoRemoval();
        return;
      }
      if (event.key.toLowerCase() === "f") {
        event.preventDefault();
        searchInput?.focus();
        searchInput?.select();
        return;
      }
      const step = event.key === "-" ? 1 : event.key === "=" || event.key === "+" ? -1 : 0;
      if (!step) return;
      event.preventDefault();
      size.set(size.columns + step);
      return;
    }

    if (isEditableTarget(event.target)) return;

    if (event.key === "/" && !event.altKey) {
      event.preventDefault();
      searchInput?.focus();
      searchInput?.select();
      return;
    }

    if (!event.altKey && items.length > 0) {
      if (size.grid && event.key.startsWith("Arrow")) {
        event.preventDefault();
        const idx = current ? items.findIndex((g) => g.id === current.id) : 0;
        const nextIdx = adjacentCard(size.grid, idx, event.key);
        const next = items[nextIdx];
        if (next) {
          selectedId = next.id;
          scrollCardIntoView(next.id);
        }
        return;
      }

      if (event.key === "Enter" && current && current.offline === null && !permissionBlocked(current)) {
        const active = document.activeElement;
        const onSelectedCard =
          active === document.body ||
          (active instanceof HTMLElement && active.closest(".card")?.getAttribute("data-id") === current.id);
        if (onSelectedCard) {
          event.preventDefault();
          nav.go({ name: "launch", gameId: current.id });
        }
      }
    }
  }
</script>

<svelte:window onclick={dismissOnBlank} {onkeydown} onpointerdown={onpointerdown} />

{#if library.games.length === 0}
  <EmptyLibrary />
{:else}
  <div class="body" class:floating class:minimized class:docked={floating && !!current && !minimized && !narrow.current}
    style:--grid-gap={activeSkin().gridGap + "px"}>
    <div class="collection" inert={narrow.current && sheet && !!current}>
      <header bind:this={toolbar} class:over-art={toolbarOverArt} data-tauri-drag-region>
        <div class="heading" class:sr={floating} data-tauri-drag-region>
          <h1>{t(LIBRARY_FILTERS.find((f) => f.filter === filter)!.label)}</h1>
          <span class="count">{items.length}</span>
        </div>
        <label class="field search">
          <Icon name="search" size={15} stroke={1.5} />
          <span class="sr">{t("搜索")}</span>
          <input bind:this={searchInput} type="search" placeholder={t("搜索标题或品牌")} bind:value={query} />
        </label>
        <div class="tools">
          {#if size.choices.length > 1}
            <GridSize choices={size.choices} columns={size.columns} onpick={(n) => size.set(n)} />
          {/if}
          <label class="pill sort">
            <span>{sorts.find((s) => s.value === prefs.librarySort)?.label}</span>
            <Icon name="chevron-down" size={14} stroke={1.5} />
            <select value={prefs.librarySort} onchange={(e) => setSort(e.currentTarget.value as LibrarySort)} aria-label={t("排序")}>
              {#each sorts as s (s.value)}
                <option value={s.value}>{s.label}</option>
              {/each}
            </select>
          </label>
        </div>
        <AddGameButton compact={floating} />
      </header>

      <main class="scroll grid-wrap" bind:this={size.scroller}
        use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: (scale, at) => size.pinch(scale, at), onend: () => size.pinchEnd() }}>
        {#if items.length === 0}
          <div class="none">{t("没有匹配的游戏")}</div>
        {/if}
        <span class="sr" aria-live="polite">{moved}</span>
        <div
          class="grid" class:covers-only={!prefs.showCardTitles}
          style:grid-template-columns={size.template}
          style:--cover-height={size.height}
          bind:this={size.grid}
          use:fadeOnFilter={floating ? filter : null}
          bind:clientWidth={size.width}
          use:cardDrag={{
            movable: !query.trim(),
            selected: current?.id ?? null,
            onhold: device.touch ? (id) => (manageId = id) : null,
            onpreview: (ids) => (preview = ids),
            onmove: (ids, id) => {
              library.move(ids, id);
              selectedId = id;
              moved = t("已移到第 {0} 位", ids.indexOf(id) + 1);
            },
          }}
        >
          {#each items as game (game.id)}
            {@const blocked = permissionBlocked(game)}
            <LibraryCard {game} {size} {blocked} selected={!minimized && current?.id === game.id}
              onfocus={() => { if (spatialNav.active) selectedId = game.id; }}
              onclick={() => pick(game)}
              oncontextmenu={(e) => openContextMenu(e, game)}
              ondblclick={() => game.offline === null && !blocked && nav.go({ name: "launch", gameId: game.id })}
            />
          {/each}
        </div>
      </main>
    </div>

    {#if sheet && narrow.current && current}
      <button class="shade" onclick={closeSheet} aria-label={t("关闭详情")}></button>
    {/if}
    {#if floating && compactGame}
      {@const game = compactGame}
      <ResumeGame {game} visible={showCompact} now={library.now} onexpand={expandCompact}
        unavailable={game.offline || permissionBlocked(game) ? offlineLabel(game) : undefined} />
    {/if}
    {#if current}
      {@const game = current}
      <aside inert={minimized} class="detail" class:cover-wash={!floating} class:open={sheet} aria-label={t("游戏详情")} style:--cover-hue={tint}>
        <button class="icon-btn d-close" bind:this={closeButton} class:over-art={closeOverArt} onclick={closeSheet} aria-label={floating && !narrow.current ? t("收起详情") : t("关闭详情")}>
          <Icon name={floating ? "chevron-right" : "close"} stroke={1.5} />
        </button>
        <div class="scroll detail-body" bind:this={detailBody}>
          <Cover {game} hero blend={floating && !reduced.current} ontint={(hue) => { tint = hue; }}>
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
          <div class="info theme-panel" class:cover-wash={floating}>
            {#key game.id}
              <h2 lang="ja">{game.title}</h2>
              {#if bylineLabel(game.brand, game.year)}<div class="byline" lang="ja">{bylineLabel(game.brand, game.year)}</div>{/if}
            {/key}

            {#if game.offline || permissionBlocked(game)}
              {@const blocked = permissionBlocked(game)}
              <div class="notice" role="status" style="margin-top: 22px">
                <Icon name={blocked ? "shield" : game.offline === "disk" ? "disk" : "folder-question"} />
                <div style="min-width: 0">
                  <div style="color: var(--fg); font-weight: 500">
                    {blocked ? t("需要文件访问权限") : game.offline === "disk" ? t("所在磁盘未连接") : t("找不到文件夹")}
                  </div>
                  <div class="mono" style="margin-top: 2px">{game.path}</div>
                </div>
              </div>
            {/if}

            <div class="game-actions" class:tight={game.offline || permissionBlocked(game)}>
              {#if permissionBlocked(game)}
                <button class="primary" data-pad-default disabled={androidStorage.busy} onclick={() => void androidStorage.request()}>
                  <span>{t("去授权")}</span>
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 4h6v6M12 4l-7.5 7.5"></path></svg>
                </button>
              {:else if game.offline === "missing"}
                <button class="primary" data-pad-default disabled={library.relocating === game.id} onclick={() => void library.relocate(game.id)}>
                  <Icon name="folder" size={15} stroke={1.5} />
                  <span>{library.relocating === game.id && library.relocateStatus ? library.relocateStatus : t("重新定位…")}</span>
                </button>
              {:else}
                <button
                  class="primary"
                  data-pad-default
                  aria-disabled={game.offline === "disk" ? "true" : undefined}
                  onclick={() => game.offline === null && nav.go({ name: "launch", gameId: game.id })}
                >
                  <Icon name="play" size={14} />
                  <span>{game.lastPlayed === null ? t("开始游戏") : t("继续游戏")}</span>
                </button>
              {/if}
              <button
                class="ghost fav"
                class:on={game.favorite}
                aria-label={t("收藏")}
                aria-pressed={game.favorite}
                title={t("收藏")}
                onclick={() => void library.toggleFavorite(game.id)}
              >
                <svg width="16" height="16" viewBox="0 0 16 16" fill={game.favorite ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.7 3.9L8 11l-3.4 1.9.7-3.9L2.4 6.3l3.9-.5z"></path></svg>
              </button>
              <button
                class="ghost"
                aria-label={t("此游戏的设置")}
                title={t("此游戏的设置")}
                onclick={() => { library.focus = game.id; nav.go({ name: "game-settings", gameId: game.id }); }}
              >
                <Icon name="sliders" />
              </button>
              <div class="more">
                <button
                  class="ghost"
                  aria-label={t("更多操作")}
                  aria-haspopup="menu"
                  aria-expanded={popup === "menu"}
                  bind:this={moreButton}
                  onclick={() => (popup = popup === "menu" ? "none" : "menu")}
                >
                  <Icon name="more" />
                </button>
                {#if popup === "menu"}
                  <ManageMenu {game} onclose={closePopup}
                    onvndb={() => (popup = "vndb")} onrename={() => (popup = "rename")} onremove={(copy) => remove(game, copy)} />
                {/if}
              </div>
            </div>
            {#if game.offline === "missing" && !permissionBlocked(game)}
              <button class="quiet remove" onclick={() => void remove(game)}>{t("从游戏库移除")}</button>
            {/if}

            <div class="rule"></div>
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
          </div>
          <div class="extras theme-panel">
            <div class="quick-links">
              <button class="quick-link" onclick={() => { library.focus = game.id; nav.go({ name: "game-files", gameId: game.id }); }}>
                <Icon name="folder" size={14} />
                <span>{t("游戏文件")}</span>
              </button>
              <button class="quick-link" onclick={() => { library.focus = game.id; nav.go({ name: "game-run", gameId: game.id }); }}>
                <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 3.2L12.5 8l-8 4.8z"></path></svg>
                <span>{t("运行其他文件")}</span>
              </button>
              {#if canReveal(game.path)}
                <button class="quick-link span-all" title={game.path} disabled={game.offline !== null || permissionBlocked(game)} onclick={() => reveal(game.path)}>
                  <Icon name="folder" size={14} />
                  <span>{t(revealLabel())}</span>
                </button>
              {/if}
            </div>
            {#if game.lastPlayed !== null}
              <div class="activity">
                <div class="trend-head"><span>{t("近 30 天")}</span><span>{game.sessions30} {t("次")}</span></div>
                <div class="trend" role="img" aria-label={t("近 30 天每日游玩时长")}>
                  {#each trendBars(game.daily, 34) as day, i (i)}
                    <span class="tb" class:on={day.on} style="height: {day.h}px"></span>
                  {/each}
                </div>
              </div>
            {/if}
          </div>
        </div>
      </aside>
      {#if popup === "vndb"}
        <Vndb {game} onclose={closePopup} />
      {:else if popup === "rename"}
        <EditTitle {game} onclose={closePopup} />
      {/if}
    {/if}
  </div>
{/if}

{#if contextMenu && contextGame}
  <div class="context-wrap">
    <ManageMenu
      game={contextGame}
      position={{ x: contextMenu.x, y: contextMenu.y }}
      canLaunch={contextGame.offline === null && !permissionBlocked(contextGame)}
      onlaunch={() => nav.go({ name: "launch", gameId: contextGame.id })}
      onsettings={() => { library.focus = contextGame.id; nav.go({ name: "game-settings", gameId: contextGame.id }); }}
      onclose={() => (contextMenu = null)}
      onvndb={() => { contextMenu = null; popup = "vndb"; }}
      onrename={() => { contextMenu = null; popup = "rename"; }}
      onremove={async (copy) => { await remove(contextGame, copy); contextMenu = null; }}
    />
  </div>
{/if}

{#if managed}
  {@const removedGame = managed}
  <PhoneManageSheet
    game={managed}
    returnTo={selectedId}
    inDetail={false}
    onclose={() => (manageId = null)}
    onremoved={(deletedCopy) => {
      manageId = null;
      undoToast = deletedCopy ? null : { id: removedGame.id, title: removedGame.title, key: ++toastSeq };
    }}
  />
{/if}

{#if undoToast}
  <div
    class="undo-toast"
    role="status"
    aria-live="polite"
    onmouseenter={() => (undoHover = true)}
    onmouseleave={() => (undoHover = false)}
  >
    <span class="undo-text">
      <span class="undo-msg">{t("已从游戏库移除")}</span>
      <span class="undo-sep" aria-hidden="true">·</span>
      <span class="undo-title" lang="ja">{undoToast.title}</span>
    </span>
    <button type="button" class="undo-btn" disabled={undoing} onclick={() => void undoRemoval()}>
      {t("撤销")}
    </button>
    <button type="button" class="undo-close" aria-label={t("关闭")} onclick={() => (undoToast = null)}>
      <Icon name="close" size={13} stroke={1.6} />
    </button>
  </div>
{/if}

<style>
  .collection {
    flex: 1 1 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    container-type: inline-size;
  }
  header, .heading, .tools {
    display: flex;
    align-items: center;
    gap: 10px;
    white-space: nowrap;
  }
  header {
    min-height: 66px;
    box-sizing: border-box;
    padding: 10px 24px 10px 30px;
    flex: none;
    flex-wrap: wrap;
  }
  .heading { margin-right: auto; }
  h1 {
    margin: 0;
    font-size: 16px;
    font-weight: 600;
    letter-spacing: 0.01em;
  }
  .count { font-size: 13px; color: var(--fg3); }
  .search {
    width: min(28cqw, 192px);
    height: 36px;
    border-radius: 99px;
    padding-inline: 14px;
  }
  .search:focus-within, .sort:has(select:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .sort { position: relative; border-radius: 99px; padding-inline: 7px; }
  header :global(.add-game > .primary) {
    height: 36px;
    font-size: 13px;
    padding: 0 13px;
    background: var(--field);
    color: var(--fg);
  }
  header :global(.add-game > .primary:hover) { background: var(--sel); }
  @container (max-width: 640px) {
    header { gap: 6px; padding-inline: 16px; }
    .search { flex: 1; min-width: 96px; }
    header :global(.add-game > button span), .count { display: none; }
    .tools { gap: 4px; }
  }
  @container (max-width: 490px) {
    .heading { width: 100%; }
    .search { min-width: min(100%, 100px); }
  }
  .sort select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .body {
    position: relative;
    flex: 1 1 0;
    min-height: 0;
    display: flex;
  }
  .grid-wrap {
    flex: 1 1 0;
    min-width: 0;
    overflow: hidden auto;
    /* Keep the scrollbar's room even when nothing scrolls, so the grid does
       not change scale between a long list and a short one. */
    scrollbar-gutter: stable;
    padding: 10px 24px 48px 30px;
  }
  .grid {
    grid-auto-flow: row dense;
    position: relative;
    display: grid;
    column-gap: var(--grid-gap);
    row-gap: 14px;
  }
  .grid.covers-only { row-gap: var(--grid-gap); }
  .none {
    padding: 48px 0;
    text-align: center;
    font-size: 13px;
    color: var(--fg3);
  }
  .detail {
    position: relative;
    flex: 0 0 340px;
    min-width: 0;
    --hero-height: clamp(235px, 42vh, 348px);
  }
  .detail-body {
    position: relative;
    height: 100%;
    box-sizing: border-box;
    overflow-x: hidden;
    overflow-y: auto;
    padding: 28px;
    display: flex;
    flex-direction: column;
  }
  .d-close {
    display: none;
    position: absolute;
    z-index: 2;
    top: 14px;
    right: 14px;
    width: 40px;
    height: 40px;
    border-radius: 20px;
  }
  .detail h2 {
    margin: 24px 0 6px;
    font-size: 22px;
    line-height: 1.35;
    font-weight: 600;
    text-wrap: pretty;
    overflow-wrap: anywhere;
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
  .reveal:hover {
    background: rgba(20, 20, 20, 0.86);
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
  .rehide:hover {
    background: rgba(20, 20, 20, 0.8);
  }
  .reveal:focus-visible,
  .rehide:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .game-actions { margin-top: 22px; }
  .game-actions.tight, .floating .game-actions { margin-top: 12px; }
  .game-actions .primary { font-size: 13px; }
  .more {
    position: relative;
  }
  .remove {
    align-self: flex-start;
    margin: 12px 0 0 -8px;
  }
  .quick-links {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    margin-top: 16px;
  }
  .quick-link {
    all: unset;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 34px;
    padding: 0 10px;
    border-radius: 99px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12.5px;
    text-align: center;
    line-height: 1.1;
    cursor: pointer;
  }
  .quick-link:hover:not(:disabled) {
    background: var(--sel);
    color: var(--fg);
  }
  .quick-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .quick-link:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .quick-link.span-all {
    grid-column: 1 / -1;
  }
  .rule {
    height: 1px;
    background: var(--line);
    margin: 20px 0 16px;
  }
  .meta {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    column-gap: 12px;
    row-gap: 12px;
    margin: 0;
    font-size: 13px;
  }
  .meta dt {
    color: var(--fg3);
  }
  .meta dd {
    margin: 0;
    color: var(--fg);
    text-align: right;
    font-variant-numeric: tabular-nums;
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
  .cp:hover {
    background: var(--hover);
  }
  .cp:has(select:focus-visible) {
    outline: 2px solid var(--accent);
  }
  .cp select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .activity { margin-top: 24px; }
  .floating .activity { margin-top: 16px; }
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
    height: 36px;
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
  .shade {
    all: unset;
    display: none;
    position: absolute;
    inset: 0;
    z-index: 2;
    background: rgba(0, 0, 0, 0.28);
    cursor: pointer;
  }
  .floating {
    --detail-width: 368px;
    --toolbar-height: 56px;
  }
  .floating header {
    position: relative;
    z-index: 1;
    padding: 24px 22px 0 26px;
    gap: 14px;
  }
  /* The header follows the sliding panel. The grid changes column count
     once and reflows inside a full-width scroller, so moving tiles stay visible. */
  @media (min-width: 1101px) {
    .floating {
      --travel: calc(var(--detail-width) - 12px);
      --slide: .32s cubic-bezier(.2, .8, .2, 1);
    }
    .floating header {
      padding-right: 34px;
      transition: margin-right var(--slide);
    }
    .floating.docked header, .floating.docked .grid { margin-right: var(--travel); }
    .floating .detail {
      position: absolute;
      inset: 0 0 0 auto;
      width: var(--detail-width);
      z-index: 2;
      transition: transform var(--slide), opacity var(--slide), visibility .32s;
    }
    .floating.minimized .detail {
      visibility: hidden;
      transform: translateX(100%);
      opacity: 0;
    }
    .floating .grid-wrap { overflow-anchor: none; }
  }
  .floating .collection { position: relative; }
  .floating .search, .floating .tools, .floating header :global(.add-game > button),
  .floating .d-close.over-art {
    background: var(--glass-fill);
    box-shadow: var(--glass-shadow);
    -webkit-backdrop-filter: var(--glass-blur);
    backdrop-filter: var(--glass-blur);
  }
  .floating .search, .floating .tools, .floating header :global(.add-game > button), .floating .d-close {
    transition: background-color .22s, box-shadow .22s, translate .22s ease-out, transform .18s;
  }
  @media (prefers-reduced-motion: no-preference) {
    .floating header.over-art .search, .floating header.over-art .tools,
    .floating header.over-art :global(.add-game > button), .floating .d-close.over-art {
      translate: 0 -3px;
    }
  }
  .floating .search, .floating .tools, .floating header :global(.add-game > button) {
    color: var(--fg);
    height: var(--toolbar-height);
    border-radius: 99px;
  }
  .floating .search {
    width: min(42%, 320px);
    padding-inline: 22px;
    margin-right: auto;
    gap: 12px;
  }
  .floating header :global(.add-game > button) { width: var(--toolbar-height); }
  .floating .tools { padding: 0 20px 0 14px; flex-direction: row-reverse; }
  .floating .sort { color: var(--fg); }
  .floating .grid { row-gap: 26px; }
  /* Scroll behind the controls without moving the first row at rest. */
  .floating .grid-wrap {
    margin-top: calc(-1 * var(--toolbar-height));
    padding: calc(var(--toolbar-height) + 36px) 24px 68px 26px;
    scroll-padding-top: calc(var(--toolbar-height) + 24px);
    --fade: linear-gradient(to bottom, transparent 16px, #0001 34px, #0005 56px, #000c 76px, #000 90px);
    -webkit-mask-image: var(--fade);
    mask-image: var(--fade);
  }
  .floating.minimized .grid-wrap { padding-bottom: 120px; }
  .floating .detail {
    --hero-height: clamp(170px, 35vh, 302px);
    --cover-motion: .32s cubic-bezier(.2, .8, .2, 1);
    background: transparent;
  }
  .floating .detail-body {
    container-type: inline-size;
    padding: 29px 26px 24px;
    scrollbar-width: none;
    mask-image: linear-gradient(transparent, #000 20px, #000 calc(100% - 16px), transparent);
  }
  .floating .detail-body > :global(.hero) {
    z-index: 1;
    /* Animate both dimensions so the panels below follow the cover's bottom edge. */
    --art-width: min(100cqw - 40px, var(--hero-height) * var(--ratio));
    /* Lower wider art clear of the collapse button, including its white rim. */
    margin-top: clamp(0px, (var(--ratio) - .75) * 224px, 56px);
    width: var(--art-width);
    height: calc(var(--art-width) / var(--ratio));
    background: var(--panel);
  }
  @media (prefers-reduced-motion: no-preference) {
    .floating .detail-body > :global(.hero) {
      transition: width var(--cover-motion), height var(--cover-motion), margin-top var(--cover-motion), box-shadow var(--cover-motion);
    }
    .floating .info { transition: background-color var(--cover-motion); }
    .floating .info h2, .floating .byline { animation: caption-in .22s ease-out; }
  }
  @keyframes caption-in {
    from { opacity: 0; transform: translateY(4px); }
  }
  .floating .rehide {
    left: 8px;
    right: auto;
  }
  .floating .info.theme-panel {
    background-color: var(--tint);
    background-image: linear-gradient(transparent, var(--panel) 60%);
    --overlap: min(14vh, 112px);
    margin-top: calc(-1 * var(--overlap));
    padding: var(--overlap) 18px 20px;
  }
  .floating .extras {
    margin-top: 18px;
    padding: 16px 18px;
  }
  .floating .quick-links { margin-top: 0; }
  .floating .detail-body > * { flex-shrink: 0; }
  .floating .detail h2, .floating .byline { text-align: center; }
  .floating .detail h2 { margin: 16px 0 4px; font-size: 19px; }
  .floating .primary:not(:disabled, [aria-disabled="true"]) {
    box-shadow: var(--button-shadow);
  }
  .floating .meta { row-gap: 8px; }
  .floating .rule { visibility: hidden; margin: 14px 0 0; }
  .floating .d-close {
    display: grid;
    top: 24px;
    right: 18px;
    width: 42px;
    height: 42px;
    border-radius: 50%;
    color: var(--fg);
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  @container (max-width: 600px) {
    .floating header { padding: 16px 16px 0; gap: 8px; }
    .floating .search { padding-inline: 12px; }
    .floating .tools { padding-inline: 6px; }
    .floating .grid-wrap { padding-inline: 16px; }
  }
  @media (max-width: 1100px) {
    .detail {
      position: absolute;
      top: 0;
      right: 0;
      bottom: 0;
      width: min(360px, 100%);
      z-index: 3;
      box-shadow: -16px 0 40px rgba(0, 0, 0, 0.18);
      transform: translateX(100%);
      visibility: hidden;
      transition: transform 0.22s cubic-bezier(0.2, 0.8, 0.2, 1), visibility 0.22s;
    }
    .floating .detail { width: min(var(--detail-width), 100%); box-shadow: none; }
    .detail.open {
      transform: none;
      visibility: visible;
    }
    .shade { display: block; }
    /* Fade only the library content, keeping the canvas continuous across
       the sidebar and safe areas. The clear layer still dismisses the sheet. */
    .floating .shade { background: transparent; }
    .floating .collection[inert] { opacity: .48; filter: blur(3px); }
    @media (prefers-reduced-motion: no-preference) {
      .floating .collection { transition: opacity .22s ease, filter .22s ease; }
    }
    .d-close {
      display: grid;
    }
  }
  .undo-toast {
    position: fixed;
    left: 50%;
    bottom: 24px;
    transform: translateX(-50%);
    z-index: 60;
    display: flex;
    align-items: center;
    gap: 8px;
    max-width: min(460px, calc(100vw - 32px));
    padding: 7px 8px 7px 14px;
    border-radius: 14px;
    background: color-mix(in srgb, var(--pop) 92%, transparent);
    backdrop-filter: blur(20px);
    -webkit-backdrop-filter: blur(20px);
    box-shadow: 0 0 0 1px var(--line), 0 14px 36px rgba(0, 0, 0, 0.16), 0 2px 6px rgba(0, 0, 0, 0.06);
    animation: undo-in 0.2s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  :global(:root[data-theme="dark"]) .undo-toast {
    box-shadow: 0 0 0 1px var(--line), 0 16px 40px rgba(0, 0, 0, 0.42), 0 2px 6px rgba(0, 0, 0, 0.2);
  }
  .undo-text {
    display: flex;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
    font-size: 13px;
    line-height: 18px;
  }
  .undo-msg {
    flex: 0 0 auto;
    color: var(--fg);
    font-weight: 500;
  }
  .undo-sep {
    flex: 0 0 auto;
    color: var(--fg3);
  }
  .undo-title {
    min-width: 0;
    color: var(--fg2);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .undo-btn {
    all: unset;
    flex: 0 0 auto;
    height: 28px;
    padding: 0 11px;
    border-radius: 8px;
    background: var(--field);
    color: var(--accent);
    font-size: 12.5px;
    font-weight: 500;
    display: inline-flex;
    align-items: center;
    cursor: pointer;
    white-space: nowrap;
  }
  .undo-btn:hover {
    background: var(--sel);
  }
  .undo-btn:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .undo-close {
    all: unset;
    flex: 0 0 auto;
    width: 26px;
    height: 26px;
    border-radius: 7px;
    color: var(--fg3);
    display: grid;
    place-items: center;
    cursor: pointer;
  }
  .undo-close:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .undo-close:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @keyframes undo-in {
    from {
      opacity: 0;
      transform: translate(-50%, 10px) scale(0.97);
    }
    to {
      opacity: 1;
      transform: translateX(-50%);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .detail, .floating header, .floating .detail {
      transition: none;
    }
    .undo-toast {
      animation: none;
    }
  }
</style>
