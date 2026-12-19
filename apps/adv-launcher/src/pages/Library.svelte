<script lang="ts" module>
  let rememberedScroll: { id: string | null; top: number } = { id: null, top: 0 };
</script>

<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import VndbLink from "../components/VndbLink.svelte";
  import DetailSaveRow from "../components/DetailSaveRow.svelte";
  import AddGameButton from "../components/AddGameButton.svelte";
  import { t } from "../lib/i18n.svelte";
  import Cover from "../components/Cover.svelte";
  import EmptyLibrary from "../components/EmptyLibrary.svelte";
  import Icon from "../components/Icon.svelte";
  import { gameStorage, type GameCopy } from "../lib/game-storage.svelte";
  import ManageMenu from "../components/ManageMenu.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import Vndb from "../components/Vndb.svelte";
  import EditTitle from "../components/EditTitle.svelte";
  import GridSize from "../components/GridSize.svelte";
  import { sortGames, type LibrarySort } from "../lib/arrange";
  import { CardSize } from "../lib/card-size.svelte";
  import { cardDrag } from "../lib/card-drag";
  import { gridZoom } from "../lib/grid-zoom";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import { trendBars } from "../lib/stats";
  import { bylineLabel, codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { library } from "../lib/library.svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { nav } from "../lib/nav.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { device } from "../lib/device.svelte";
  import { canReveal, reveal, revealLabel } from "../lib/reveal";
  import type { Codepage } from "../lib/host";
  import type { Game, LibraryFilter } from "../lib/types";

  let { filter }: { filter: LibraryFilter } = $props();

  const titles: Record<LibraryFilter, string> = {
    all: t("全部游戏"),
    recent: t("最近游玩"),
    favorite: t("收藏"),
    unstarted: t("未开始"),
  };

  const sorts: { value: LibrarySort; label: string }[] = [
    { value: "recent", label: t("最近游玩") },
    { value: "custom", label: t("自定义") },
    { value: "title", label: t("标题") },
    { value: "brand", label: t("品牌") },
    { value: "year", label: t("发行年份") },
  ];

  let query = $state("");
  let searchInput = $state<HTMLInputElement | null>(null);
  let selectedId = $state<string | null>(library.takeFocus());
  /** The detail panel is a sheet over the grid on narrow windows. */
  let sheet = $state(false);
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

  const size = new CardSize("cardWide", 24, 96, 260);

  function setSort(sort: LibrarySort) {
    prefs.librarySort = sort;
    savePrefs();
  }
  const current = $derived<Game | undefined>(items.find((g) => g.id === selectedId) ?? items[0]);

  function pick(game: Game) {
    selectedId = game.id;
    sheet = true;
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
  const canDismissLibrary = $derived(popup !== "none" || contextMenu !== null || sheet);
  $effect(() => {
    if (!canDismissLibrary) return;
    return nav.onBack(() => {
      if (contextMenu) contextMenu = null;
      else if (popup !== "none") popup = "none";
      else sheet = false;
      return true;
    });
  });

  // Controller Y opens or closes the "更多操作" menu for the selected game.
  $effect(() => {
    if (!current || contextMenu || manageId || popup === "vndb" || popup === "rename") return;
    return spatialNav.onMore(() => {
      popup = popup === "menu" ? "none" : "menu";
      return true;
    });
  });

  onMount(() => {
    if (size.scroller && selectedId && rememberedScroll.id === selectedId) {
      size.scroller.scrollTop = rememberedScroll.top;
    }
  });

  // Preserve the selected game and grid scroll across sub-pages and layout changes.
  onDestroy(() => {
    const id = device.phone ? selectedId : (selectedId ?? current?.id ?? null);
    rememberedScroll = { id, top: size.scroller?.scrollTop ?? 0 };
    if (!library.focus && id) library.focus = id;
  });

  /** A press outside the menu and its button closes the menu. */
  function onpointerdown(event: PointerEvent) {
    if (popup === "menu" && !(event.target instanceof Element && event.target.closest(".more"))) popup = "none";
    if (contextMenu && !(event.target instanceof Element && event.target.closest(".context-wrap"))) contextMenu = null;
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
      if (popup === "none" && sheet) sheet = false;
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
      const cols = Math.max(1, size.columns);
      const delta =
        event.key === "ArrowRight" ? 1
        : event.key === "ArrowLeft" ? -1
        : event.key === "ArrowDown" ? cols
        : event.key === "ArrowUp" ? -cols
        : 0;
      if (delta !== 0) {
        event.preventDefault();
        const idx = current ? items.findIndex((g) => g.id === current.id) : 0;
        const nextIdx = Math.max(0, Math.min(items.length - 1, idx + delta));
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

<svelte:window {onkeydown} onpointerdown={onpointerdown} />

{#if library.games.length === 0}
  <EmptyLibrary />
{:else}
  <header data-tauri-drag-region>
    <h1>{titles[filter]}</h1>
    <span class="count">{items.length}</span>
    <div style="flex: 1" data-tauri-drag-region></div>
    <label class="field search">
      <Icon name="search" size={15} stroke={1.5} />
      <span class="sr">{t("搜索")}</span>
      <input bind:this={searchInput} type="search" placeholder={t("搜索标题或品牌")} bind:value={query} />
    </label>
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
    <AddGameButton />
  </header>

  <div class="body">
    <main class="scroll grid-wrap" bind:this={size.scroller}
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
          <button
            class="card"
            data-id={game.id}
            class:on={current?.id === game.id}
            class:gone={game.offline !== null || blocked}
            onfocus={() => { if (spatialNav.active) selectedId = game.id; }}
            onclick={() => pick(game)}
            oncontextmenu={(e) => openContextMenu(e, game)}
            ondblclick={() => game.offline === null && !blocked && nav.go({ name: "launch", gameId: game.id })}
            aria-label={game.offline === "disk"
              ? `${game.title}，${t("磁盘未连接")}`
              : blocked
                ? `${game.title}，${t("需要文件访问权限")}`
                : game.offline
                  ? `${game.title}，${t("找不到文件夹")}`
                  : game.title}
          >
            <Cover {game}>
              {#snippet children({ hidden })}
                {#if hidden}<span class="veil">{t("已遮挡")}</span>{/if}
                {#if game.offline || blocked}
                  <span class="badge" aria-hidden="true">
                    <Icon name={blocked ? "shield" : "unlink"} size={12} stroke={1.6} />
                    <span>{offlineLabel(game)}</span>
                  </span>
                {/if}
              {/snippet}
            </Cover>
            <div class="names">
              <span class="ttl" lang="ja">{game.title}</span>
              {#if game.brand}<span class="sub" lang="ja">{game.brand}</span>{/if}
            </div>
          </button>
        {/each}
      </div>
    </main>

    {#if sheet}
      <button class="shade" onclick={closeSheet} aria-label={t("关闭详情")}></button>
    {/if}
    {#if current}
      {@const game = current}
      <aside class="detail" class:open={sheet} aria-label={t("游戏详情")}>
        <div class="dbd {game.cover}" style:background-size="cover" style:background-position="center" style:background-image={game.coverUrl ? `url("${game.coverUrl}")` : undefined} aria-hidden="true"></div>
        <div class="dscrim" aria-hidden="true"></div>
        <div class="scroll detail-body">
          <button class="icon-btn d-close" onclick={closeSheet} aria-label={t("关闭详情")}>
            <Icon name="close" stroke={1.5} />
          </button>
          <Cover {game} style="width: 180px; flex: 0 0 auto; border-radius: 8px; box-shadow: 0 18px 40px rgba(0,0,0,.24), 0 0 0 1px var(--line)">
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

          <div class="actions" style="margin-top: {game.offline || permissionBlocked(game) ? 12 : 22}px">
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
            {#if game.engine}<dt>{t("引擎")}</dt><dd>{game.engine}</dd>{/if}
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
            <div style="margin-top: 24px">
              <div class="trend-head"><span>{t("近 30 天")}</span><span>{game.sessions30} {t("次")}</span></div>
              <div class="trend" role="img" aria-label={t("近 30 天每日游玩时长")}>
                {#each trendBars(game.daily, 34) as day, i (i)}
                  <span class="tb" class:on={day.on} style="height: {day.h}px"></span>
                {/each}
              </div>
            </div>
          {/if}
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
  :global([data-touch]) .card { -webkit-touch-callout: none; user-select: none; }
  header {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 24px 14px 32px;
    flex-wrap: wrap;
  }
  h1 {
    margin: 0;
    font-size: 15px;
    font-weight: 600;
    letter-spacing: 0.01em;
  }
  .count {
    font-size: 13px;
    color: var(--fg3);
  }
  .search {
    width: 240px;
  }
  .sort {
    position: relative;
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
    padding: 10px 32px 48px;
  }
  .grid {
    position: relative;
    display: grid;
    column-gap: 24px;
    row-gap: 22px;
  }
  .none {
    padding: 48px 0;
    text-align: center;
    font-size: 13px;
    color: var(--fg3);
  }
  .card {
    all: unset;
    position: relative;
    display: flex;
    flex-direction: column;
    gap: 9px;
    cursor: pointer;
    min-width: 0;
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
    scale: 1.04;
    opacity: 1;
  }
  .card:global(.lifted) :global(.cv),
  .card:global(.dragging) :global(.cv) {
    box-shadow: 0 0 0 1px var(--line), 0 18px 36px rgba(0, 0, 0, 0.26);
  }
  .grid:global(.arranging) .card {
    cursor: grabbing;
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
  .grid:not(:global(.arranging)) .card:hover :global(.cv) {
    transform: translateY(-2px);
    box-shadow: 0 0 0 1px var(--line), 0 8px 20px rgba(0, 0, 0, 0.12);
  }
  .card.on :global(.cv) {
    box-shadow: 0 0 0 2px var(--bg), 0 0 0 4px var(--accent);
  }
  .card:focus-visible :global(.cv) {
    outline: 2px solid var(--accent);
    outline-offset: 4px;
  }
  .names {
    /* Even height so rows stay uniform while arranging. */
    min-height: 44px;
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }
  .ttl {
    flex: 0 0 auto;
    font-size: 13px;
    line-height: 1.5;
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
  .sub {
    font-size: 12px;
    line-height: 16px;
    color: var(--fg3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .veil {
    position: absolute;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 9px;
    border-radius: 999px;
    background: rgba(20, 20, 20, 0.72);
    color: #fff;
    font-size: 11px;
    white-space: nowrap;
  }
  .badge {
    position: absolute;
    left: 6px;
    bottom: 6px;
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 3px 8px 3px 6px;
    border-radius: 999px;
    background: rgba(20, 20, 20, 0.78);
    color: #fff;
    font-size: 11px;
    line-height: 14px;
    white-space: nowrap;
  }

  .detail {
    position: relative;
    flex: 0 0 340px;
    overflow: hidden;
    overflow: clip;
    isolation: isolate;
    contain: paint;
    background: var(--panel);
    border-left: 1px solid var(--line);
    /* The panel is its own layer, so a hovered card does not repaint the blur
       below; the blur itself stays painted into it once. A layer of its own
       would make the compositor redo the 60px blur on every window frame. */
    will-change: transform;
  }
  .dbd {
    position: absolute;
    inset: -25%;
    filter: blur(60px) saturate(1.2);
    opacity: 0.75;
  }
  .dscrim {
    position: absolute;
    inset: 0;
    background: linear-gradient(180deg, rgba(249, 249, 247, 0.2) 0%, rgba(249, 249, 247, 0.7) 40%, #f9f9f7 64%);
  }
  :global([data-theme="dark"]) .dscrim {
    background: linear-gradient(180deg, rgba(24, 24, 26, 0.15) 0%, rgba(24, 24, 26, 0.7) 40%, #18181a 64%);
  }
  .detail-body {
    position: relative;
    height: 100%;
    box-sizing: border-box;
    overflow-x: hidden;
    overflow-y: auto;
    padding: 32px 28px 28px;
    display: flex;
    flex-direction: column;
  }
  .d-close {
    display: none;
    position: absolute;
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
  .actions {
    display: flex;
    gap: 8px;
  }
  .actions .primary {
    flex: 1;
    min-width: 0;
  }
  .ghost.fav.on {
    color: var(--accent);
  }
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
    border-radius: 9px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12.5px;
    white-space: nowrap;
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
    margin: 26px 0 20px;
  }
  .meta {
    display: grid;
    grid-template-columns: auto 1fr;
    column-gap: 20px;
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
    .detail.open {
      transform: none;
      visibility: visible;
    }
    .shade {
      display: block;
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
    .detail {
      transition: none;
    }
    .undo-toast {
      animation: none;
    }
  }
</style>
