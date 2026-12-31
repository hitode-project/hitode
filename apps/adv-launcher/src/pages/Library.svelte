<script lang="ts" module>
  let rememberedScroll = 0;
</script>

<script lang="ts">
  import { libraryShortcutsBlocked } from "../lib/dialog-focus";
  import { flushSync, onMount } from "svelte";
  import ResumeGame from "../components/ResumeGame.svelte";
  import { MediaQuery } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import { anchorAt, fadeOnFilter, resize, watchOverlap } from "../lib/reflow";
  import DetailExtras from "../components/DetailExtras.svelte";
  import DetailMetadata from "../components/DetailMetadata.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import LibraryGrid from "../components/LibraryGrid.svelte";
  import DetailCover from "../components/DetailCover.svelte";
  import GameActions from "../components/GameActions.svelte";
  import EmptyLibrary from "../components/EmptyLibrary.svelte";
  import Icon from "../components/Icon.svelte";
  import { gameStorage, type GameCopy } from "../lib/game-storage.svelte";
  import ManageMenu from "../components/ManageMenu.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import CoverEditor from "../components/CoverEditor.svelte";
  import Vndb from "../components/Vndb.svelte";
  import EditTitle from "../components/EditTitle.svelte";
  import GridSize from "../components/GridSize.svelte";
  import { lastPlayedGame, type LibrarySort } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { adjacentCard } from "../lib/card-drag";
  import { gridZoom } from "../lib/grid-zoom";
  import { appearance, prefs, savePrefs } from "../lib/prefs.svelte";
  import { bylineLabel } from "../lib/format";
  import { lastGame, showLastGame } from "../lib/last-game.svelte";
  import { LIBRARY_FILTERS, library, type LibraryView } from "../lib/library.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { device } from "../lib/device.svelte";
  import type { Game, LibraryFilter, PlayabilityFilter } from "../lib/types";
  import { EASE, MOTION } from "../lib/motion";
  import { motionMs, reduced } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";

  let { filter, view }: { filter: LibraryFilter; view: LibraryView } = $props();

  const sorts: { value: LibrarySort; label: string }[] = [
    { value: "recent", label: t("最近游玩") },
    { value: "custom", label: t("自定义") },
    { value: "title", label: t("标题") },
    { value: "brand", label: t("品牌") },
    { value: "year", label: t("发行年份") },
  ];

  const visit = nav.visit;
  let query = $state(visit.libraryQuery ?? "");
  $effect(() => { visit.libraryQuery = query; });
  let searchInput = $state<HTMLInputElement | null>(null);
  let searchWidth = $state(0);
  /** The "更多操作" menu or a dialog it opens. */
  let popup = $state<"none" | "menu" | "vndb" | "cover" | "rename">("none");
  let moreButton = $state<HTMLButtonElement | null>(null);
  let contextMenu = $state<{ gameId: string; x: number; y: number } | null>(null);
  const contextGame = $derived(contextMenu ? library.get(contextMenu.gameId) : undefined);
  let manageId = $state<string | null>(null);
  const managed = $derived(manageId ? library.get(manageId) : undefined);
  const undoToast = $derived(view.removal);
  let undoHover = $state(false);
  let removeError = $state("");

  $effect(() => {
    if (!undoToast || undoHover || undoToast.busy) return;
    const timer = setTimeout(() => (view.removal = null), 6000);
    return () => clearTimeout(timer);
  });

  /** The order shown while a card is dragged. */
  let preview = $state<string[] | null>(null);
  const items = $derived(library.visible(filter, query, preview));
  const playCounts = $derived(library.playabilityCounts(filter, query));
  const playLabel = $derived(
    prefs.libraryPlayability === "playable"
      ? t("可玩 {0}", playCounts.playable)
      : prefs.libraryPlayability === "unplayable"
        ? t("不可玩 {0}", playCounts.unplayable)
        : t("可玩 {0}/{1}", playCounts.playable, playCounts.all),
  );
  const unlinkedCount = $derived(library.games.reduce((count, g) => count + (g.offline === "unlinked" ? 1 : 0), 0));

  const floating = $derived(appearance.floatingLibrary);
  const narrow = new MediaQuery("(max-width: 1100px)");
  const size = new CardSize("cardWide", 96, 260);
  const compactGame = $derived((view.compactId && library.get(view.compactId)) || lastPlayedGame(library.games));
  let tint = $state<number>();
  let detailBody = $state<HTMLElement>();
  let toolbar = $state<HTMLElement>();
  let closeButton = $state<HTMLButtonElement>();
  let toolbarOverArt = $state(false);
  let closeOverArt = $state(false);
  const current = $derived(view.selectedId ? items.find((game) => game.id === view.selectedId) : undefined);
  const detail = $derived(view.detailOpen ? current : undefined);
  const minimized = $derived(floating && !detail && !narrow.current);
  const showCompact = $derived(floating && !view.dismissed && !detail);

  // Filtering or removing the selection leaves the grid unselected.
  $effect(() => {
    if (view.selectedId && !current) {
      view.clearSelection();
      popup = "none";
    }
  });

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
      if (prefs.libraryPlayability !== "all") {
        prefs.libraryPlayability = "all";
        savePrefs();
      }
      if (filter !== "all") nav.home("all");
    }
    pick(game);
  }

  // Reuse the zoom animation and its scroll anchor when the detail column changes width.
  // FLIP the header controls with compositor transforms instead of animating margin-right.
  function setDetailOpen(open: boolean, anchorId = current?.id) {
    const apply = () => {
      if (open) view.detailOpen = true;
      else view.clearSelection();
    };
    const { grid, scroller } = size;
    if (view.detailOpen === open || narrow.current || !grid || !scroller) {
      apply();
      return;
    }
    const headerItems = toolbar ? Array.from(toolbar.children) as HTMLElement[] : [];
    const headerBefore = !reduced.current ? headerItems.map((el) => el.getBoundingClientRect().left) : [];
    const rect = anchorId
      ? grid.querySelector(`.card[data-id="${CSS.escape(anchorId)}"]`)?.getBoundingClientRect()
      : undefined;
    const point = rect && { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
    void resize(grid, scroller, () => {
      flushSync(apply);
      size.width = grid.clientWidth;
      if (headerBefore.length) {
        const duration = floating ? MOTION.panel : MOTION.medium;
        const after = headerItems.map((el) => el.getBoundingClientRect().left);
        headerItems.forEach((el, i) => {
          const dx = headerBefore[i]! - after[i]!;
          if (Math.abs(dx) > 0.5) {
            el.animate(
              [{ transform: `translate3d(${dx}px, 0, 0)` }, { transform: "none" }],
              { duration, easing: EASE.glide },
            );
          }
        });
      }
    }, point);
  }

  function setSort(sort: LibrarySort) {
    prefs.librarySort = sort;
    savePrefs();
  }

  function setPlayability(mode: PlayabilityFilter) {
    prefs.libraryPlayability = mode;
    savePrefs();
  }

  function pick(game: Game) {
    view.selectedId = game.id;
    setDetailOpen(true, game.id);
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
    view.selectedId = game.id;
    popup = "none";
    contextMenu = { gameId: game.id, x: event.clientX, y: event.clientY };
  }

  function closeSheet() {
    const active = document.activeElement;
    if (active instanceof HTMLElement && active.closest(".grid .card, aside.detail")) active.blur();
    if (showCompact && compactGame) view.dismiss();
    if (floating && detail) {
      view.compactId = detail.id;
      view.dismissed = false;
    }
    setDetailOpen(false);
    popup = "none";
    contextMenu = null;
  }

  function closePopup() {
    popup = "none";
    if (moreButton) {
      moreButton.focus();
    } else if (view.selectedId) {
      size.grid?.querySelector<HTMLElement>(`.card[data-id="${CSS.escape(view.selectedId)}"]`)?.focus({ preventScroll: true });
    }
  }

  async function remove(game: Game, copy: GameCopy | null = null) {
    await gameStorage.removeGame(game.id, copy);
    if (view.selectedId === game.id) view.clearSelection();
    popup = "none";
    view.removed(game, !!copy);
  }

  async function undoRemoval() {
    const restoredId = await view.undoRemoval();
    if (restoredId) view.selectedId = restoredId;
  }

  function offlineLabel(game: Game): string {
    if (game.offline === "unlinked") return t("未在本机");
    return game.offline === "disk" ? t("未连接") : permissionBlocked(game) ? t("无权限") : t("找不到");
  }


  // The back gesture (Android) closes the menu or dialog, then the detail sheet.
  const canDismissLibrary = $derived(
    popup !== "none" || contextMenu !== null || (showCompact && !!compactGame) || !!current,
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
    if (!current || contextMenu || manageId || popup === "vndb" || popup === "cover" || popup === "rename") return;
    return spatialNav.onMore(() => {
      if (current && !view.detailOpen) pick(current);
      popup = popup === "menu" ? "none" : "menu";
      return true;
    });
  });

  $effect(() => {
    void current?.id;
    removeError = "";
    if (detailBody) detailBody.scrollTop = 0;
  });

  onMount(() => {
    if (size.grid && size.scroller) {
      // Lay the cards out at their real width first, or the place is that of another row.
      const { grid, scroller } = size;
      flushSync(() => { size.width = grid.clientWidth; });
      scroller.scrollTop = rememberedScroll;
    }
    showLastGame(size.scroller);
    if (query && !spatialNav.active) {
      const target = detailBody?.querySelector<HTMLElement>(".game-actions .settings") ?? searchInput;
      target?.focus({ preventScroll: true });
    }
  });

  /** A press outside the menu and its button closes the menu. */
  function onpointerdown(event: PointerEvent) {
    if (popup === "menu" && !(event.target instanceof Element && event.target.closest(".more"))) popup = "none";
    if (contextMenu && !(event.target instanceof Element && event.target.closest(".context-wrap"))) contextMenu = null;
  }

  function dismissOnBlank(event: MouseEvent) {
    if (popup !== "none" || contextMenu) return;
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
    el?.scrollIntoView({ block: "nearest", behavior: reduced.current ? "instant" : "smooth" });
    el?.focus({ preventScroll: true });
  }

  function onkeydown(event: KeyboardEvent) {
    if (event.isComposing || event.defaultPrevented || libraryShortcutsBlocked()) return;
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
      if (event.key === "0") {
        event.preventDefault();
        const mid = size.choices[Math.floor(size.choices.length / 2)];
        if (mid) size.set(mid);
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
        const focusedId = document.activeElement?.closest<HTMLElement>(".card[data-id]")?.dataset.id;
        const idx = items.findIndex((g) => g.id === (focusedId ?? current?.id ?? lastGame.id));
        const first = idx < 0 && size.scroller ? anchorAt(size.grid, size.scroller) : null;
        const next = idx >= 0
          ? items[adjacentCard(size.grid, idx, event.key)]
          : items.find((game) => game.id === first?.dataset.id) ?? items[0];
        if (next) {
          if (!floating && !narrow.current) pick(next);
          else view.selectedId = next.id;
          scrollCardIntoView(next.id);
        }
        return;
      }

      if (device.canLaunch && event.key === "Enter" && current && current.offline === null && !permissionBlocked(current)) {
        const active = document.activeElement;
        const onSelectedCard =
          (active === document.body && !!detail) ||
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
  <div class="body" class:floating class:minimized class:docked={!!detail && !narrow.current}>
    <div class="collection" inert={narrow.current && !!detail}>
      <header bind:this={toolbar} class:over-art={toolbarOverArt} data-tauri-drag-region>
        <div class="heading" class:sr={floating} data-tauri-drag-region use:fadeOnFilter={{ filter: floating ? null : filter, axis: "y" }}>
          <h1>{t(LIBRARY_FILTERS.find((f) => f.filter === filter)!.label)}</h1>
          <span class="count">{items.length}</span>
        </div>
        <label class="field search">
          <Icon name="search" size={15} stroke={1.5} />
          <span class="sr">{t("搜索")}</span>
          <input bind:this={searchInput} type="search" bind:clientWidth={searchWidth}
            placeholder={t(searchWidth < 132 ? "搜索" : "搜索标题或品牌")} bind:value={query} />
          {#if query}
            <button type="button" class="clear-search" aria-label={t("清除")} onclick={() => { query = ""; searchInput?.focus(); }}>
              <Icon name="close" size={13} stroke={1.7} />
            </button>
          {/if}
        </label>
        <div class="tools">
          {#if size.choices.length > 1}
            <span class="grid-size-wrap">
              <GridSize choices={size.choices} columns={size.columns} onpick={(n) => size.set(n)} />
              {#if floating}<span class="tools-sep" aria-hidden="true"></span>{/if}
            </span>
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
          {#if floating}<span class="tools-sep" aria-hidden="true"></span>{/if}
          <button
            type="button"
            class="pill icon-tool refresh-tool"
            class:spinning={library.refreshing}
            disabled={library.refreshing}
            aria-label={t("刷新可玩状态")}
            title={t("刷新可玩状态")}
            onclick={() => void library.refreshAvailability()}
          >
            <Icon name="refresh" size={14} stroke={1.6} />
          </button>
          <label class="pill sort play-select" class:active={prefs.libraryPlayability !== "all"} title={playLabel}>
            <span class="play-icon">
              <Icon name="filter" size={14} stroke={1.6} />
              {#if prefs.libraryPlayability !== "all"}<span class="filter-dot" aria-hidden="true"></span>{/if}
            </span>
            <span class="play-text">{playLabel}</span>
            <span class="play-chev"><Icon name="chevron-down" size={14} stroke={1.5} /></span>
            <select
              value={prefs.libraryPlayability}
              onchange={(e) => setPlayability(e.currentTarget.value as PlayabilityFilter)}
              aria-label={t("可玩状态")}
            >
              <option value="all">{t("全部状态（{0}）", playCounts.all)}</option>
              <option value="playable">{t("可玩（{0}）", playCounts.playable)}</option>
              <option value="unplayable">{t("不可玩（{0}）", playCounts.unplayable)}</option>
            </select>
          </label>
          {#if unlinkedCount > 0}
            {#if floating}<span class="tools-sep" aria-hidden="true"></span>{/if}
            <button
              type="button"
              class="pill icon-tool unlinked-tool"
              aria-label={t("扫描文件夹并关联游戏…")}
              title={t("关联 {0} 款", unlinkedCount)}
              onclick={() => nav.go({ name: "save-sync" }, { matchUnlinked: true })}
            >
              <Icon name="folder" size={14} stroke={1.5} />
              <span class="badge-n">{unlinkedCount}</span>
            </button>
          {/if}
        </div>
        <AddGameButton compact={floating} />
      </header>

      <div class="grid-stage" style:--glow-hue={detail ? tint : undefined}>
        <main class="scroll grid-wrap" bind:this={size.scroller} onscroll={(event) => (rememberedScroll = event.currentTarget.scrollTop)}
          use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: (scale, at) => size.pinch(scale, at), onend: () => size.pinchEnd() }}>
          <LibraryGrid {size} {items} {filter} {query} bind:preview {minimized} selected={detail || spatialNav.active ? current?.id ?? null : null}
            onhold={(id) => (manageId = id)} onselect={(id) => (view.selectedId = id)}
            onpick={pick} oncontext={openContextMenu} />
        </main>
      </div>
    </div>

    {#if narrow.current && detail}
      <button class="shade" onclick={closeSheet} aria-label={t("关闭详情")} transition:fade={{ duration: motionMs("base") }}></button>
    {/if}
    {#if floating && compactGame}
      {@const game = compactGame}
      <ResumeGame {game} visible={showCompact} scroller={size.scroller} ondismiss={view.dismiss} now={library.now} onexpand={expandCompact}
        unavailable={game.offline || permissionBlocked(game) ? offlineLabel(game) : undefined} />
    {/if}
    {#if detail}
      {@const game = detail}
      <aside class="detail open" class:cover-wash={!floating} aria-label={t("游戏详情")} style:--cover-hue={tint}
        transition:fly={{ x: "100%", duration: motionMs(floating && !narrow.current ? "panel" : "medium") }}>
        <button class="icon-btn d-close" bind:this={closeButton} class:over-art={closeOverArt} onclick={closeSheet} aria-label={floating && !narrow.current ? t("收起详情") : t("关闭详情")}>
          {#if floating}
            <Icon name="chevron-right" stroke={1.5} />
          {:else}
            <span><Icon name="close" size={14} stroke={1.7} /></span>
          {/if}
        </button>
        <div class="detail-stage">
          <div class="scroll detail-body" bind:this={detailBody}>
            <DetailCover {game} blend={floating && !reduced.current} ontint={(hue) => { tint = hue; }} />
            <div class="info" class:theme-panel={floating} class:cover-wash={floating}>
              {#key game.id}
                <h2 lang={textLang(game.title)} data-title={game.id}>{game.title}</h2>
                {#if bylineLabel(game.brand, game.year)}<div class="byline" lang={textLang(game.brand)}>{bylineLabel(game.brand, game.year)}</div>{/if}
              {/key}

              <GameActions {game}>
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
                      oncover={() => (popup = "cover")} onvndb={() => (popup = "vndb")} onrename={() => (popup = "rename")} onremove={(copy) => remove(game, copy)} />
                  {/if}
                </div>
              </GameActions>
              {#if game.offline === "missing" && !permissionBlocked(game)}
                <button class="quiet remove" onclick={() => remove(game).catch((error) => { removeError = String(error); })}>{t("从游戏库移除")}</button>
                {#if removeError}<p role="alert">{removeError}</p>{/if}
              {/if}

              <div class="rule"></div>
              <DetailMetadata {game} />
            </div>
            <div class="extras" class:theme-panel={floating}>
              <DetailExtras {game} />
            </div>
          </div>
        </div>
      </aside>
    {/if}
    {#if current && popup === "cover"}
      <CoverEditor game={current} onclose={closePopup} />
    {:else if current && popup === "vndb"}
      <Vndb game={current} onclose={closePopup} />
    {:else if current && popup === "rename"}
      <EditTitle game={current} onclose={closePopup} />
    {/if}
  </div>
{/if}

{#if contextMenu && contextGame}
  <div class="context-wrap">
    <ManageMenu
      game={contextGame}
      position={{ x: contextMenu.x, y: contextMenu.y }}
      canLaunch={contextGame.offline === null && !permissionBlocked(contextGame)}
      onlaunch={(game) => nav.go({ name: "launch", gameId: game.id })}
      onsettings={(game) => nav.go({ name: "game-settings", gameId: game.id })}
      onclose={() => (contextMenu = null)}
      oncover={() => { contextMenu = null; popup = "cover"; }}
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
    returnTo={view.selectedId}
    inDetail={false}
    onclose={() => (manageId = null)}
    onremoved={(deletedCopy) => {
      manageId = null;
      view.removed(removedGame, deletedCopy);
    }}
  />
{/if}

{#if undoToast}
  <div
    class="undo-toast"
    role="status"
    aria-live="polite"
    transition:fly={{ y: 12, duration: motionMs("base") }}
    onmouseenter={() => (undoHover = true)}
    onmouseleave={() => (undoHover = false)}
  >
    <span class="undo-text">
      <span class="undo-msg">{t(undoToast.failed ? "撤销失败，请重试。" : "已从游戏库移除")}</span>
      <span class="undo-sep" aria-hidden="true">·</span>
      <span class="undo-title" lang={textLang(undoToast.title)}>{undoToast.title}</span>
    </span>
    <button type="button" class="undo-btn" disabled={undoToast.busy} onclick={() => void undoRemoval()}>
      {t("撤销")}
    </button>
    <button type="button" class="undo-close" aria-label={t("关闭")} onclick={() => (view.removal = null)}>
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
  input::-webkit-search-cancel-button {
    display: none;
  }
  .clear-search {
    all: unset;
    flex: none;
    width: 22px;
    height: 22px;
    margin-right: -4px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    color: var(--fg3);
    cursor: pointer;
  }
  .clear-search:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .clear-search:focus-visible {
    outline: 2px solid var(--accent);
  }
  .search:focus-within, .sort:has(select:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .sort { position: relative; border-radius: 99px; padding-inline: 7px; }
  .play-select { font-variant-numeric: tabular-nums; }
  .play-select.active { color: color-mix(in srgb, var(--accent) 88%, var(--fg)); }
  .play-icon {
    position: relative;
    display: none;
    place-items: center;
  }
  .filter-dot {
    position: absolute;
    top: -2px;
    right: -3px;
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--accent);
  }
  .play-chev { display: inline-flex; align-items: center; }
  .icon-tool {
    border-radius: var(--radius-pill);
    padding: 0;
    width: var(--action-height);
    justify-content: center;
    color: var(--fg2);
    gap: 3px;
  }
  .icon-tool:hover:not(:disabled) { color: var(--fg); }
  .icon-tool:disabled { opacity: 0.6; cursor: default; }
  .unlinked-tool {
    width: auto;
    padding: 0 8px;
    color: color-mix(in srgb, var(--accent) 88%, var(--fg));
  }
  .badge-n { font-size: var(--text-caption); font-weight: 600; font-variant-numeric: tabular-nums; }
  .refresh-tool.spinning :global(svg) { animation: lib-spin 0.75s linear infinite; }
  @keyframes lib-spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) {
    .refresh-tool.spinning :global(svg) { animation: none; }
  }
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
  .grid-stage {
    flex: 1 1 0;
    min-width: 0;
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
  .body:not(.floating).docked .collection { margin-right: 340px; }
  .detail {
    position: absolute;
    inset: 0 0 0 auto;
    z-index: 2;
    width: 340px;
    min-width: 0;
    --hero-height: clamp(235px, 42vh, 348px);
  }
  .detail-stage {
    height: 100%;
    min-height: 0;
  }
  .detail-body {
    position: relative;
    height: 100%;
    box-sizing: border-box;
    overflow-x: hidden;
    overflow-y: auto;
    scrollbar-width: none;
    padding: 28px;
    display: flex;
    flex-direction: column;
  }
  .detail-body::-webkit-scrollbar {
    display: none;
  }
  /* Lower wider art clear of the top-right close button in the split layout. */
  .body:not(.floating) .detail-body > :global(.hero) {
    margin-top: clamp(0px, (var(--ratio, 0.714) - 0.72) * 160px, 24px);
  }
  .d-close {
    display: grid;
    position: absolute;
    z-index: 2;
    top: 14px;
    right: 14px;
    width: 40px;
    height: 40px;
    border-radius: 20px;
  }
  /* Keep the close button cleanly inset with a generous circular hit area. */
  .body:not(.floating) .d-close {
    top: 10px;
    right: 10px;
    width: 36px;
    height: 36px;
    background: transparent;
    border-radius: 50%;
  }
  .d-close span {
    display: grid;
    place-items: center;
    width: 30px;
    height: 30px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--panel) 78%, transparent);
    -webkit-backdrop-filter: blur(12px);
    backdrop-filter: blur(12px);
    color: var(--fg2);
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.08), inset 0 0 0 1px var(--line);
    transition: background-color var(--motion-fast) ease, color var(--motion-fast) ease, transform var(--motion-fast) var(--ease-glide);
  }
  .d-close:hover span {
    background: var(--panel);
    color: var(--fg);
    transform: scale(1.05);
  }
  .d-close:active span {
    transform: scale(0.94);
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
  .more {
    position: relative;
  }
  .remove {
    align-self: flex-start;
    margin: 12px 0 0 -8px;
  }
  .rule {
    height: 1px;
    background: var(--line);
    margin: 20px 0 16px;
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
    --toolbar-height: 46px;
  }
  .floating header {
    position: relative;
    z-index: 1;
    padding: 20px 22px 0 26px;
    gap: 12px;
  }
  /* The header follows the sliding panel. The grid changes column count
     once and reflows inside a full-width scroller, so moving tiles stay visible. */
  @media (min-width: 1101px) {
    .floating {
      --travel: calc(var(--detail-width) - 12px);
      --slide: .3s var(--ease-glide);
    }
    .floating header {
      padding-right: 34px;
    }
    .floating.docked header, .floating.docked :global(.grid) { margin-right: var(--travel); }
    .floating .detail { width: var(--detail-width); }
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
    transition: background-color var(--motion-base) ease, transform var(--motion-base) var(--ease-glide);
  }
  .floating header.over-art .search, .floating header.over-art .tools,
  .floating header.over-art :global(.add-game > button), .floating .d-close.over-art {
    background: color-mix(in srgb, var(--panel) 84%, transparent);
  }
  .floating .search, .floating .tools, .floating header :global(.add-game > button) {
    box-sizing: border-box;
    color: var(--fg);
    height: var(--toolbar-height);
    border-radius: 99px;
  }
  .floating .search {
    flex: 1 1 120px;
    min-width: 96px;
    max-width: 300px;
    padding-inline: 14px;
    margin-right: auto;
    gap: 8px;
    color: var(--fg2);
  }
  .floating .search input { font-size: 13.5px; }
  .floating header :global(.add-game > button) { width: var(--toolbar-height); }
  .floating .tools {
    padding: 6px;
    gap: 6px;
    flex-direction: row-reverse;
  }
  .grid-size-wrap {
    display: contents;
  }
  .tools-sep {
    flex: none;
    width: 1px;
    height: 18px;
    background: var(--line);
  }
  .floating .sort {
    height: 34px;
    padding: 0 10px;
    font-size: 13px;
    font-weight: 500;
    color: var(--fg);
  }
  .floating .play-select.active {
    color: color-mix(in srgb, var(--accent) 88%, var(--fg));
  }
  .floating .icon-tool {
    height: 34px;
    width: 34px;
  }
  .floating .unlinked-tool {
    width: auto;
    padding: 0 9px;
  }
  /* Keep the fade mask on a non-scrolling wrapper so WebKit keeps the scroller
     on its 120Hz composited async scrolling path. */
  .floating .grid-stage {
    margin-top: calc(-1 * var(--toolbar-height));
    --fade: linear-gradient(to bottom, transparent 12px, #0001 28px, #0006 48px, #000d 66px, #000 80px);
    -webkit-mask-image: var(--fade);
    mask-image: var(--fade);
  }
  .floating .grid-wrap {
    overflow-anchor: none;
    padding: calc(var(--toolbar-height) + 32px) 24px 68px 26px;
    scroll-padding-top: calc(var(--toolbar-height) + 20px);
  }
  .floating.minimized .grid-wrap { padding-bottom: 120px; }
  .floating .detail {
    --hero-height: clamp(170px, 35vh, 302px);
    --cover-motion: .3s var(--ease-glide);
    background: transparent;
  }
  .floating .detail-stage {
    -webkit-mask-image: linear-gradient(transparent, #000 20px, #000 calc(100% - 16px), transparent);
    mask-image: linear-gradient(transparent, #000 20px, #000 calc(100% - 16px), transparent);
  }
  .floating .detail-body {
    container-type: inline-size;
    padding: 29px 26px 24px;
    scrollbar-width: none;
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
    .floating .info h2, .floating .byline { animation: caption-in var(--motion-medium) ease-out; }
  }
  @keyframes caption-in {
    from { opacity: 0; transform: translateY(4px); }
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
  .floating .detail-body > * { flex-shrink: 0; }
  .floating .detail h2, .floating .byline { text-align: center; }
  .floating .detail h2 { margin: 16px 0 4px; font-size: 19px; }
  .floating .rule { visibility: hidden; margin: 14px 0 0; }
  .floating .d-close {
    top: 24px;
    right: 18px;
    width: 42px;
    height: 42px;
    border-radius: 50%;
    color: var(--fg);
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  @container (max-width: 740px) {
    .play-select:not(:lang(zh)) .play-text,
    .play-select:not(:lang(zh)) .play-chev { display: none; }
    .play-select:not(:lang(zh)) .play-icon { display: grid; }
    .play-select:not(:lang(zh)) { width: var(--action-height); padding: 0; justify-content: center; }
    .floating .sort.play-select:not(:lang(zh)) { width: 34px; padding: 0; justify-content: center; }
  }
  @container (max-width: 560px) {
    .play-select .play-text,
    .play-select .play-chev { display: none; }
    .play-select .play-icon { display: grid; }
    .play-select { width: var(--action-height); padding: 0; justify-content: center; }
    .floating .sort.play-select { width: 34px; padding: 0; justify-content: center; }
  }
  @container (max-width: 600px) {
    .grid-size-wrap { display: none; }
    .floating header { padding: 16px 16px 0; gap: 8px; }
    .floating .search { padding-inline: 12px; }
    .floating .tools { padding: 6px; gap: 6px; }
    .floating .grid-wrap { padding-inline: 16px; }
  }
  @media (max-width: 1100px) {
    .detail {
      width: min(360px, 100%);
      z-index: 3;
      box-shadow: -16px 0 40px rgba(0, 0, 0, 0.18);
    }
    .floating .detail { width: min(var(--detail-width), 100%); box-shadow: none; }
    .shade { display: block; }
    /* Static blur on the fading shade avoids per-frame full-tree Gaussian re-blur. */
    .floating .shade {
      background: color-mix(in srgb, var(--bg) 16%, transparent);
      -webkit-backdrop-filter: blur(3px);
      backdrop-filter: blur(3px);
    }
    .floating .collection[inert] { opacity: .52; }
    @media (prefers-reduced-motion: no-preference) {
      .floating .collection { transition: opacity var(--motion-medium) ease; }
    }
    @media (prefers-reduced-transparency: reduce) {
      .floating .shade {
        background: rgba(0, 0, 0, 0.24);
        -webkit-backdrop-filter: none;
        backdrop-filter: none;
      }
    }
  }
  .undo-toast {
    position: fixed;
    left: 50%;
    bottom: 24px;
    transform: translateX(-50%);
    z-index: 30;
    display: flex;
    align-items: center;
    gap: 8px;
    max-width: min(460px, calc(100vw - 32px));
    padding: 7px 8px 7px 14px;
    border-radius: 14px;
    background: color-mix(in srgb, var(--pop) 92%, transparent);
    backdrop-filter: var(--toast-blur, blur(20px));
    -webkit-backdrop-filter: var(--toast-blur, blur(20px));
    box-shadow: 0 0 0 1px var(--line), 0 14px 36px rgba(0, 0, 0, 0.16), 0 2px 6px rgba(0, 0, 0, 0.06);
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
