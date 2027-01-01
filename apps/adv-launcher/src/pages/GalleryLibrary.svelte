<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";
  import { tick } from "svelte";
  import { fade, fly, scale } from "svelte/transition";
  import AddGameButton from "../components/AddGameButton.svelte";
  import AndroidStorageBanner from "../components/AndroidStorageBanner.svelte";
  import JitBanner from "../components/JitBanner.svelte";
  import UnsentNotice from "../components/UnsentNotice.svelte";
  import UpdateNotice from "../components/UpdateNotice.svelte";
  import EmptyLibrary from "../components/EmptyLibrary.svelte";
  import CoverEditor from "../components/CoverEditor.svelte";
  import EditTitle from "../components/EditTitle.svelte";
  import ManageMenu from "../components/ManageMenu.svelte";
  import PhoneManageSheet from "../components/PhoneManageSheet.svelte";
  import PhoneArrangeSheet from "../components/PhoneArrangeSheet.svelte";
  import Vndb from "../components/Vndb.svelte";
  import LibraryFilters from "../components/LibraryFilters.svelte";
  import LibraryGrid from "../components/LibraryGrid.svelte";
  import ImmersiveLibrary from "../components/ImmersiveLibrary.svelte";
  import CollageLibrary from "../components/CollageLibrary.svelte";
  import DetailCover from "../components/DetailCover.svelte";
  import DetailExtras from "../components/DetailExtras.svelte";
  import DetailMetadata from "../components/DetailMetadata.svelte";
  import GameActions from "../components/GameActions.svelte";
  import Icon from "../components/Icon.svelte";
  import StickerSize from "../components/StickerSize.svelte";
  import SettingsAccent from "../components/SettingsAccent.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import { device } from "../lib/device.svelte";
  import { dialogFocus, libraryShortcutsBlocked } from "../lib/dialog-focus";
  import { gameStorage, type GameCopy } from "../lib/game-storage.svelte";
  import { lastGame } from "../lib/last-game.svelte";
import { library, type LibraryView } from "../lib/library.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { nav } from "../lib/nav.svelte";
  import { t } from "../lib/i18n.svelte";
  import { CardSize } from "../lib/card-size.svelte";
  import { COLLAGE_GEARS, collageGearIndex } from "../lib/collage";
  import { columnsFor } from "../lib/arrange";
  import { gridZoom } from "../lib/grid-zoom";
  import { adjacentCard } from "../lib/card-drag";
  import type { Game, LibraryFilter, PlayabilityFilter } from "../lib/types";
  import { motionMs, reduced } from "../lib/reduced-motion";

  let { view, filter }: { view: LibraryView; filter: LibraryFilter } = $props();
  const inlineSearch = new MediaQuery("(min-width: 1480px)");
  const phone = $derived(device.phone);
  const collage = $derived(appearance.skin.layout === "collage");
  const desktop = new CardSize("cardWide", 96, 260);
  const mobile = new CardSize("cardPhone", 56, 200);
  const size = $derived(phone ? mobile : desktop);
  let preview = $state<string[] | null>(null);
  let query = $state("");
  let searching = $state(false);
  let input = $state<HTMLInputElement>();
  const collapsible = $derived(collage && !inlineSearch.current);
  const expanded = $derived(collapsible && (searching || !!query));
  function expandSearch(_node: HTMLElement) {
    if (reduced.current || !collapsible) return { duration: 0 };
    return {
      duration: 240,
      easing: (t: number) => 1 - (1 - t) ** 3,
      css: (t: number) =>
        `transform-origin:left center;transform:translateX(${(1 - t) * -10}px) scaleX(${0.75 + 0.25 * t});opacity:${t}`,
    };
  }
  let palette = $state(false);
  let shelf = $state<CollageLibrary>();
  let sorting = $state(false);
  let inspector = $state(false);
  let manageId = $state<string | null>(null);
  let manageAnchor = $state<{ x: number; y: number } | null>(null);
  let modalDialog = $state<{ kind: "cover" | "vndb" | "rename"; gameId: string } | null>(null);
  const manage = $derived(manageId ? library.get(manageId) : undefined);
  const modalGame = $derived(modalDialog ? library.get(modalDialog.gameId) : undefined);
  const undo = $derived(view.removal);
  let overview = $state(false);
  let last = $state<string | null>(null);
  let headerEl = $state<HTMLElement>();
  let headerHeight = $state(0);
  const headSize = $derived(Math.round(headerHeight));
  function setOverlap(value: number) {
    if (!headerEl) return;
    headerEl.style.setProperty("--overlap", String(value));
    headerEl.classList.toggle("scrolled", value > 0.001);
  }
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
  const selected = $derived(items.find((g) => g.id === view.selectedId));
  // A featured cover is a preview, not an implicit selection in the grid.
  const feature = $derived(!collage && !overview ? (selected ?? items.find((g) => g.id === lastGame.id) ?? items[0]) : undefined);
  const current = $derived(feature ?? selected);
  const paused = $derived(!!manage || !!modalGame || inspector || sorting || palette);
  const canClose = $derived(
    (collage && !!selected) || searching || !!query || palette || inspector || (overview && !collage && !!items.length),
  );

  function pick(game: Game) {
    view.selectedId = game.id;
    view.detailOpen = true;
    last = game.id;
    overview = false;
    searching = false;
    if (!collage) query = "";
    input?.blur();
  }
  function browse() {
    last = current?.id ?? null;
    view.clearSelection();
    overview = true;
  }
  function dismissOverview() {
    query = "";
    searching = false;
    const target = items.find((g) => g.id === last) ?? items[0];
    if (target) pick(target);
  }
  function more(game: Game, at?: { x: number; y: number } | HTMLElement | null) {
    manageId = game.id;
    if (!phone && !device.touch && at) {
      if (at instanceof HTMLElement) {
        const rect = at.getBoundingClientRect();
        manageAnchor = { x: Math.round(rect.left), y: Math.round(rect.bottom + 8) };
      } else {
        manageAnchor = { x: Math.round(at.x), y: Math.round(at.y) };
      }
    } else {
      manageAnchor = null;
    }
  }
  function closeManage() {
    manageId = null;
    manageAnchor = null;
  }
  async function removeFromMenu(game: Game, copy: GameCopy | null) {
    await gameStorage.removeGame(game.id, copy);
    closeManage();
    inspector = false;
    view.removed(game, !!copy);
  }
  function clear() {
    view.clearSelection();
    if (document.activeElement instanceof HTMLElement && document.activeElement.closest(".stickers, .player"))
      document.activeElement.blur();
  }
  function close() {
    if (palette) palette = false;
    else if (inspector) inspector = false;
    else if (collage && selected && document.activeElement !== input) clear();
    else if ((collage && searching) || query) {
      searching = false;
      query = "";
      input?.blur();
    } else if (collage) clear();
    else dismissOverview();
    return true;
  }
  async function search() {
    if (feature) browse();
    searching = true;
    await tick();
    input?.focus();
  }
  $effect(() => {
    if (canClose && !manage && !modalGame && !sorting) return nav.onBack(close);
  });
  $effect(() => {
    if (view.selectedId && !selected) {
      view.clearSelection();
      inspector = false;
    }
  });
  $effect(() => {
    if (manageId && !manage) closeManage();
    if (modalDialog && !modalGame) modalDialog = null;
  });
  $effect(() => {
    if (!undo || undo.busy) return;
    const timer = setTimeout(() => (view.removal = null), 5000);
    return () => clearTimeout(timer);
  });
  $effect(() => {
    if (paused) return;
    return spatialNav.onMore(() => {
      const id = document.activeElement?.closest<HTMLElement>("[data-id]")?.dataset.id;
      const target = id ? library.get(id) : current;
      if (!target) return false;
      more(target);
      return true;
    });
  });
  const takeFocus = (node: HTMLElement) => node.focus({ preventScroll: true });
  function keys(e: KeyboardEvent) {
    if (
      e.defaultPrevented ||
      e.isComposing ||
      manage ||
      modalGame ||
      sorting ||
      libraryShortcutsBlocked()
    )
      return;
    if (e.key === "Escape" && canClose) {
      e.preventDefault();
      close();
      return;
    }
    if (paused || e.altKey || e.target instanceof HTMLSelectElement) return;
    if (e.target instanceof HTMLInputElement) {
      if (e.target === input && !e.repeat && items.length && (e.key === "ArrowDown" || e.key === "Enter")) {
        e.preventDefault();
        if (e.key === "Enter") pick(items[0]!);
        else document.querySelector<HTMLElement>(".gallery-page .grid [data-id]")?.focus();
      }
      return;
    }
    if (e.key === "/" || ((e.ctrlKey || e.metaKey) && e.key === "f")) {
      e.preventDefault();
      void search();
      return;
    }
    if (!feature && (e.ctrlKey || e.metaKey) && ["+", "=", "-", "0"].includes(e.key)) {
      e.preventDefault();
      const delta = e.key === "-" ? -1 : 1;
      if (collage) {
        const idx = collageGearIndex(prefs.stickerScale);
        setPref(
          "stickerScale",
          e.key === "0" ? 1 : COLLAGE_GEARS[Math.max(0, Math.min(COLLAGE_GEARS.length - 1, idx + delta))]!,
        );
      } else if (e.key === "0") size.set(columnsFor(size.width, Math.max(size.minimum, phone ? 96 : 144), size.gap));
      else size.set(size.columns - delta);
      return;
    }
    if (feature || collage || !size.grid || !items.length || !e.key.startsWith("Arrow")) return;
    e.preventDefault();
    const id = document.activeElement?.closest<HTMLElement>("[data-id]")?.dataset.id;
    const index = items.findIndex((g) => g.id === id);
    const next = index < 0 ? 0 : adjacentCard(size.grid, index, e.key);
    (size.grid.children[next] as HTMLElement)?.focus();
  }
</script>

<svelte:window onkeydown={keys} />

{#snippet toolbar(home: boolean)}
  <header bind:this={headerEl} inert={palette} bind:clientHeight={headerHeight} data-tauri-drag-region>
    {#if home}
      <button class="tool all" aria-label={t("全部游戏")} onclick={browse}
        ><Icon name="grid" />{t("全部游戏")}<small>{items.length}</small></button
      >
    {:else}
      <nav data-pad-tabs aria-label={t("分类")}><LibraryFilters variant="gallery" {filter} /></nav>
    {/if}
    <div class="tools">
      {#if !home && (searching || !!query || inlineSearch.current || !collage)}
        <label class="search" class:overlay={collapsible} transition:expandSearch>
          <Icon name="search" />
          <input
            type="search"
            bind:this={input}
            bind:value={query}
            aria-label={t("搜索")}
            placeholder={t("搜索标题或品牌")}
          />
          {#if collage && (!inlineSearch.current || query)}<button
              aria-label={t("取消")}
              onclick={() => {
                searching = false;
                query = "";
              }}><Icon name="close" /></button
            >{/if}
        </label>
      {/if}
      <div class="commands" inert={expanded}>
        {#if home || collapsible}
          <button class="tool" aria-label={t("搜索")} onclick={search}><Icon name="search" size={18} /></button>
        {/if}
        {#if home}
          {#if prefs.libraryPlayability !== "all"}
            <label class="tool play-tool active" title={playLabel}>
              <span class="play-icon">
                <Icon name="filter" size={16} />
                <span class="filter-dot" aria-hidden="true"></span>
              </span>
              <span class="sort">{playLabel}</span>
              <span class="play-chev"><Icon name="chevron-down" /></span>
              <select
                value={prefs.libraryPlayability}
                onchange={(e) => setPref("libraryPlayability", e.currentTarget.value as PlayabilityFilter)}
                aria-label={t("可玩状态")}
              >
                <option value="all">{t("全部状态（{0}）", playCounts.all)}</option>
                <option value="playable">{t("可玩（{0}）", playCounts.playable)}</option>
                <option value="unplayable">{t("不可玩（{0}）", playCounts.unplayable)}</option>
              </select>
            </label>
          {/if}
          {#if unlinkedCount > 0}
            <button
              class="tool"
              aria-label={t("扫描文件夹并关联游戏…")}
              title={t("关联 {0} 款", unlinkedCount)}
              onclick={() => nav.go({ name: "save-sync" }, { matchUnlinked: true })}
            ><Icon name="folder" size={16} /></button>
          {/if}
        {/if}
        {#if !home}
          {#if collage}<StickerSize compact onsize={(value) => setPref("stickerScale", value)} />{/if}
          <label class="tool play-tool" class:active={prefs.libraryPlayability !== "all"} title={playLabel}>
            <span class="play-icon">
              <Icon name="filter" size={16} />
              {#if prefs.libraryPlayability !== "all"}<span class="filter-dot" aria-hidden="true"></span>{/if}
            </span>
            <span class="sort">{playLabel}</span>
            <span class="play-chev"><Icon name="chevron-down" /></span>
            <select
              value={prefs.libraryPlayability}
              onchange={(e) => setPref("libraryPlayability", e.currentTarget.value as PlayabilityFilter)}
              aria-label={t("可玩状态")}
            >
              <option value="all">{t("全部状态（{0}）", playCounts.all)}</option>
              <option value="playable">{t("可玩（{0}）", playCounts.playable)}</option>
              <option value="unplayable">{t("不可玩（{0}）", playCounts.unplayable)}</option>
            </select>
          </label>
          <button
            class="tool refresh-tool"
            class:spinning={library.refreshing}
            disabled={library.refreshing}
            aria-label={t("刷新可玩状态")}
            title={t("刷新可玩状态")}
            onclick={() => void library.refreshAvailability()}
          ><Icon name="refresh" size={16} /></button>
          {#if unlinkedCount > 0}
            <button
              class="tool"
              aria-label={t("扫描文件夹并关联游戏…")}
              title={t("关联 {0} 款", unlinkedCount)}
              onclick={() => nav.go({ name: "save-sync" }, { matchUnlinked: true })}
            ><Icon name="folder" size={16} /></button>
          {/if}
          <button class="tool arrange-tool" aria-label={t("排列")} title={t("排列")} onclick={() => (sorting = true)}>
            <span class="sort"
              >{t(
                { recent: "最近游玩", custom: "自定义", title: "标题", brand: "品牌", year: "发行年份" }[
                  prefs.librarySort
                ],
              )}</span
            ><Icon name="chevron-down" />
            {#if prefs.libraryPlayability !== "all"}<span class="arrange-dot" aria-hidden="true"></span>{/if}
          </button>
          {#if collage}
            <button
              class="tool"
              aria-label={t("摆整齐")}
              title={t("摆整齐")}
              aria-pressed={prefs.tidyCollage}
              onclick={() => setPref("tidyCollage", !prefs.tidyCollage)}><Icon name="grid" /></button
            >
            <button class="tool" aria-label={t("强调色")} aria-expanded={palette} onclick={() => (palette = !palette)}
              ><i></i></button
            >
          {:else if items.length || query}
            <button class="tool" aria-label={t("关闭")} onclick={dismissOverview}><Icon name="close" /></button>
          {/if}
        {/if}
        {#if home || collage || (!items.length && !query)}
          <button class="tool" aria-label={t("游玩统计")} onclick={() => nav.go({ name: "stats" })}
            ><Icon name="chart" size={18} /></button
          >
          <button
            class="tool settings-tool"
            aria-label={cloudSync.attentionTone !== "none" ? `${t("设置")} (${t("存档与同步")})` : t("设置")}
            title={cloudSync.attentionTone === "danger" ? t("凭据异常") : cloudSync.attentionTone === "warn" ? t("待上传") : undefined}
            onclick={() => nav.go({ name: "settings" })}
          >
            <Icon name="sliders" size={18} />
            {#if cloudSync.attentionTone !== "none"}
              <span class="sync-dot" class:danger={cloudSync.attentionTone === "danger"} aria-hidden="true"></span>
            {/if}
          </button>
          {#if library.games.length}<AddGameButton compact />{/if}
        {/if}
      </div>
    </div>
  </header>
{/snippet}

{#if phone}<JitBanner /><UpdateNotice /><UnsentNotice /><AndroidStorageBanner />{/if}
<div
  class="gallery-page"
  class:collage
  class:aligned={collage && prefs.tidyCollage}
  style:--head-size={headSize + "px"}
  inert={!!manage || inspector || sorting}
>
  {#if !library.games.length}
    {@render toolbar(false)}
    <EmptyLibrary />
  {:else if feature}
    <div class="showcase" transition:scale={{ start: 0.955, duration: motionMs("panel") }}>
      {@render toolbar(true)}
      <ImmersiveLibrary game={feature} {items} {pick} {browse} {more} inspect={() => (inspector = true)} {paused} />
    </div>
  {:else if collage}
    {@render toolbar(false)}
    <CollageLibrary
      bind:this={shelf}
      {palette}
      {items}
      {selected}
      {pick}
      {more}
      {query}
      {filter}
      {paused}
      inspect={() => (inspector = true)}
      {clear}
      bind:preview
      onoverlap={setOverlap}
    />
  {:else}
    <div class="drawer" transition:fly={{ y: "100%", opacity: 1, duration: motionMs("page") }}>
      {@render toolbar(false)}
      <div class="overview-stage">
        <main
          class="overview"
          bind:this={size.scroller}
          use:gridZoom={{
            enabled: prefs.pinchZoom,
            onpinch: (scale, at) => size.pinch(scale, at),
            onend: () => size.pinchEnd(),
          }}
        >
          <LibraryGrid
            {size}
            {items}
            {filter}
            {query}
            {phone}
            bind:preview
            onpick={pick}
            onhold={(id) => (manageId = id)}
            oncontext={(e, g) => {
              e.preventDefault();
              more(g, { x: e.clientX, y: e.clientY });
            }}
          />
        </main>
      </div>
    </div>
  {/if}
  {#if palette}
    <button
      class="scrim palette-shade"
      transition:fade={{ duration: motionMs("base") }}
      aria-label={t("关闭")}
      onclick={() => (palette = false)}
    ></button>
    <div
      class="palette"
      transition:scale={{ duration: motionMs("medium"), start: 0.9 }}
      role="dialog"
      aria-modal="true"
      aria-label={t("强调色")}
      tabindex="-1"
      {@attach dialogFocus}
      {@attach takeFocus}
    >
      <SettingsAccent preview={(accent) => shelf?.scenePreview(accent)} />
      <SettingsSeg
        variant="phone"
        label={t("主题")}
        value={prefs.theme}
        onpick={(v) => setPref("theme", v)}
        options={[
          { value: "system", label: t("自动") },
          { value: "light", label: t("浅色") },
          { value: "dark", label: t("深色") },
        ]}
      />
    </div>
  {/if}
  {#if undo}
    <div class="undo" role="status" transition:fly={{ y: 16, duration: motionMs("base") }}>
      {t(undo.failed ? "撤销失败，请重试。" : "已从游戏库移除")}
      <button
        class="quiet"
        disabled={undo.busy}
        onclick={() => void view.undoRemoval()}>{t("撤销")}</button
      >
    </div>
  {/if}
</div>

{#if inspector && current}
  {@const game = current}
  <button
    class="scrim"
    transition:fade={{ duration: motionMs("base") }}
    onclick={() => (inspector = false)}
    aria-label={t("关闭")}
  ></button>
  <div
    class="inspector theme-panel"
    transition:fly={{ duration: motionMs("medium"), y: 32 }}
    role="dialog"
    aria-modal="true"
    aria-label={t("游戏详情")}
    tabindex="-1"
    {@attach dialogFocus}
    {@attach takeFocus}
    inert={!!manage || !!modalGame}
  >
    <button class="icon-btn inspector-close" aria-label={t("关闭")} onclick={() => (inspector = false)}
      ><Icon name="close" /></button
    >
    <div class="inspector-body">
      <DetailCover {game} />
      <h2 data-title={game.id}>{game.title}</h2>
      <GameActions {game}
        ><button class="ghost" aria-label={t("更多操作")} onclick={(e) => more(game, e.currentTarget)}
          ><Icon name="more" /></button
        ></GameActions
      >
      <DetailMetadata {game} />
      <DetailExtras {game} />
    </div>
  </div>
{/if}
{#if manage && manageAnchor}
  {@const target = manage}
  <button class="scrim menu-shade" aria-label={t("关闭")} onclick={closeManage}></button>
  <ManageMenu
    game={target}
    position={manageAnchor}
    onclose={closeManage}
    oncover={() => {
      const id = target.id;
      closeManage();
      modalDialog = { kind: "cover", gameId: id };
    }}
    onvndb={() => {
      const id = target.id;
      closeManage();
      modalDialog = { kind: "vndb", gameId: id };
    }}
    onrename={() => {
      const id = target.id;
      closeManage();
      modalDialog = { kind: "rename", gameId: id };
    }}
    onremove={(copy) => removeFromMenu(target, copy)}
  />
{:else if manage}
  {@const target = manage}
  <PhoneManageSheet
    game={manage}
    returnTo={current?.id ?? null}
    onclose={closeManage}
    onremoved={(deleted) => {
      closeManage();
      inspector = false;
      view.removed(target, deleted);
    }}
  />
{/if}
{#if modalGame && modalDialog?.kind === "cover"}
  <CoverEditor game={modalGame} onclose={() => (modalDialog = null)} />
{:else if modalGame && modalDialog?.kind === "vndb"}
  <Vndb game={modalGame} onclose={() => (modalDialog = null)} />
{:else if modalGame && modalDialog?.kind === "rename"}
  <EditTitle game={modalGame} onclose={() => (modalDialog = null)} />
{/if}
{#if sorting}
  <PhoneArrangeSheet
    onsize={collage ? (value) => setPref("stickerScale", value) : undefined}
    choices={collage ? [] : size.choices}
    columns={size.columns}
    oncolumns={(n) => size.set(n)}
    onclose={() => (sorting = false)}
  />
{/if}

<style>
  .gallery-page {
    --tool-height: clamp(42px, 5.8vh, 52px);
    --edge: clamp(16px, 3.2vw, 64px);
    --surface: var(--panel);
    --surface-fg: var(--fg);
    position: relative;
    display: flex;
    flex: 1;
    flex-direction: column;
    min-height: 0;
    isolation: isolate;
    background: var(--bg-blended);
  }
  header,
  .tools,
  .tool,
  .search {
    display: flex;
    align-items: center;
    gap: clamp(6px, 0.8vw, 14px);
  }
  header {
    position: relative;
    z-index: var(--z-header);
    justify-content: space-between;
    box-sizing: border-box;
    padding: calc(var(--safe-top) + clamp(12px, 3.4vh, 30px)) max(var(--safe-right), var(--edge)) 12px
      max(var(--safe-left), var(--edge));
    flex-wrap: wrap;
  }
  .gallery-page {
    overflow: hidden;
  }
  .showcase,
  .drawer {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
  }
  .drawer {
    z-index: 1;
    background: var(--bg-blended);
  }
  .showcase {
    --surface: var(--float-surface);
    --surface-fg: var(--float-surface-fg);
  }
  /* The cover of Immersive has the right side, in large windows up to the
     corner. Only where it stacks on a phone are the tools at the right. */
  @media (min-width: 621px), (orientation: landscape) {
    .showcase header { justify-content: flex-start; }
    .showcase .tools { margin-left: 0; }
  }
  .tool,
  .search,
  .tools :global(.add-game > .icon-btn) {
    position: relative;
    border: 0;
    padding: 0;
    border-radius: var(--radius-pill);
    background: var(--surface);
    color: var(--surface-fg);
    box-shadow: var(--float-shadow);
    width: var(--tool-height);
    height: var(--tool-height);
    justify-content: center;
    cursor: pointer;
    font-weight: 600;
    font-size: 14px;
    box-sizing: border-box;
    flex: none;
  }
  .settings-tool .sync-dot {
    position: absolute;
    top: 8px;
    right: 8px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    pointer-events: none;
  }
  .settings-tool .sync-dot.danger {
    background: var(--danger);
  }
  .arrange-tool .arrange-dot {
    display: none;
    position: absolute;
    top: 8px;
    right: 8px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--accent);
    pointer-events: none;
  }
  .tool:hover,
  .tool[aria-pressed="true"] {
    box-shadow: 0 0 0 2px var(--accent-fill);
  }
  .tool:focus-visible {
    outline: 3px solid var(--accent);
  }
  .tools {
    margin-left: auto;
    min-width: 0;
    flex-wrap: wrap;
    justify-content: flex-end;
  }
  .tool.all,
  .tool:has(.sort) {
    width: auto;
    padding: 0 18px;
  }
  .all small {
    opacity: 0.7;
  }
  .tool i {
    width: 22px;
    height: 22px;
    border-radius: 50%;
    background: var(--swatch);
  }
  .search {
    padding: 0 14px;
    width: clamp(170px, 21vw, 324px);
    cursor: text;
  }
  .search input {
    border: 0;
    background: none;
    min-width: 0;
    width: 100%;
    outline: none;
  }
  .search:has(button) input::-webkit-search-cancel-button {
    display: none;
  }
  .search:focus-within {
    outline: 2px solid var(--accent);
  }
  .search button {
    border: 0;
    background: none;
    flex: none;
    display: grid;
    place-items: center;
    height: 26px;
    width: 26px;
    padding: 0;
    margin-right: -4px;
    cursor: pointer;
  }
  /* Keep the top fade mask on a non-scrolling wrapper so WebKit keeps the
     drawer scroller on its 120Hz composited async scrolling path. */
  .overview-stage {
    flex: 1;
    min-height: 0;
    display: flex;
    margin-top: calc(-1 * var(--head-size, 78px));
    --fade: linear-gradient(
      to bottom,
      transparent calc(var(--head-size, 78px) - 44px),
      #0002 calc(var(--head-size, 78px) - 24px),
      #0009 calc(var(--head-size, 78px) - 4px),
      #000 calc(var(--head-size, 78px) + 20px)
    );
    -webkit-mask-image: var(--fade);
    mask-image: var(--fade);
  }
  .overview {
    overflow: hidden auto;
    flex: 1;
    min-height: 0;
    padding: calc(var(--head-size, 78px) + 20px) var(--edge) calc(var(--safe-bottom) + 40px);
    scroll-padding-top: calc(var(--head-size, 78px) + 20px);
    --cover-radius: 16px;
  }
  .tool.play-tool {
    width: auto;
    padding: 0 12px;
    gap: 4px;
    font-variant-numeric: tabular-nums;
  }
  .tool.play-tool.active {
    color: color-mix(in srgb, var(--accent) 88%, var(--fg));
  }
  .play-tool .play-icon {
    position: relative;
    display: none;
    place-items: center;
  }
  .play-tool .filter-dot {
    position: absolute;
    top: -2px;
    right: -3px;
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--accent);
  }
  .play-tool .play-chev {
    display: inline-flex;
    align-items: center;
  }
  .play-tool select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .play-tool:has(select:focus-visible) {
    outline: 3px solid var(--accent);
  }
  .refresh-tool:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .refresh-tool.spinning :global(svg) {
    animation: gal-spin 0.75s linear infinite;
  }
  @keyframes gal-spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) {
    .refresh-tool.spinning :global(svg) { animation: none; }
  }
  .collage {
    background: linear-gradient(180deg, var(--sky-top), var(--sky-bottom, var(--sky-top)));
  }
  .collage .search {
    width: clamp(150px, 14vw, 244px);
  }
  @media (prefers-reduced-motion: reduce) {
    header,
    .gallery-page :global(button) {
      transition: none;
    }
  }
  .collage nav :global(.nav) {
    --tab: #3867c9;
    background: var(--surface);
    color: var(--tab);
    box-shadow: 0 3px 7px #15182c30;
    border-radius: 18px;
    transform: rotate(-2deg);
  }
  .collage nav :global(.nav:nth-child(2)) {
    --tab: #067b77;
    transform: rotate(2deg);
    border-radius: 14px;
  }
  .collage nav :global(.nav:nth-child(3)) {
    --tab: #a03472;
    transform: rotate(-1deg);
  }
  .collage nav :global(.nav:nth-child(4)) {
    --tab: #895416;
    transform: rotate(2deg);
    border-radius: 14px;
  }
  :global([data-theme="dark"]) .collage nav :global(.nav:not(.on)) {
    color: color-mix(in srgb, var(--tab) 32%, white);
  }
  /* These labels pop up on their own instead of sharing a thumb. */
  .collage nav :global(.nav.on::before) { content: none; }
  .collage nav :global(.nav.on) {
    background: var(--tab);
    color: white;
    box-shadow:
      0 0 0 3px var(--frame),
      0 5px 10px #15182c42;
  }
  /* Fade across the edge of the toolbar, leaving the artwork visible at rest. */
  .collage header::before,
  .collage header::after {
    content: "";
    pointer-events: none;
    position: absolute;
    z-index: -1;
    inset: 0 0 -36px;
    opacity: var(--overlap, 0);
  }
  .collage header:not(:global(.scrolled))::before,
  .collage header:not(:global(.scrolled))::after {
    visibility: hidden;
  }
  .collage header:not(:global(.scrolled))::before {
    -webkit-backdrop-filter: none;
    backdrop-filter: none;
  }
  .collage header::before {
    background-color: color-mix(in srgb, var(--header) 83%, transparent);
    -webkit-backdrop-filter: blur(12px);
    backdrop-filter: blur(12px);
    --edge-fade: linear-gradient(#000 calc(100% - 54px), #000b calc(100% - 36px), transparent);
    -webkit-mask-image: var(--edge-fade);
    mask-image: var(--edge-fade);
  }
  @media (prefers-reduced-transparency: reduce) {
    .collage header::before {
      -webkit-backdrop-filter: none;
      backdrop-filter: none;
      background-color: var(--header);
    }
  }
  .collage header::after {
    background: linear-gradient(transparent calc(100% - 52px), #1522350c calc(100% - 36px), transparent);
  }
  @media (max-width: 800px) {
    .collage header::after {
      bottom: -10px;
      background:
        linear-gradient(var(--header), var(--header)) top/100% calc(100% - 10px) no-repeat,
        radial-gradient(12px 9px at 50% 0, var(--header) 72%, transparent 100%) bottom/24px 10px repeat-x;
      opacity: calc(var(--overlap, 0) * 0.47);
    }
  }
  @media (prefers-reduced-motion: no-preference) {
    .collage header::before,
    .collage header::after {
      transition: background-color var(--motion-panel) ease;
    }
  }
  .scrim {
    all: unset;
    position: fixed;
    inset: 0;
    z-index: var(--z-scrim);
    background: var(--scrim);
  }
  .palette,
  .undo,
  .inspector {
    background: var(--panel);
    color: var(--fg);
    border-radius: min(26px, var(--panel-radius));
    box-shadow: var(--shadow);
    padding: 20px;
    position: absolute;
    z-index: var(--z-modal);
  }
  .palette-shade {
    background: var(--scrim-soft);
  }
  .menu-shade {
    z-index: calc(var(--z-popover) - 1);
    background: transparent;
  }
  .inspector-close {
    position: absolute;
    top: 14px;
    right: 14px;
    z-index: 2;
    width: 34px;
    height: 34px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    border: 0;
    background: var(--field);
    color: var(--fg2);
    cursor: pointer;
  }
  .inspector-close:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .aligned nav :global(.nav:nth-child(n)) {
    transform: none;
  }
  .collage nav :global(.nav.on:nth-child(n)) {
    transform: scale(1.045);
  }
  @media (prefers-reduced-motion: no-preference) {
    .collage nav :global(.nav),
    .tool,
    .tools :global(.add-game > .icon-btn) {
      transition:
        transform var(--motion-panel) var(--ease-bounce),
        background-color var(--motion-medium),
        color var(--motion-base),
        box-shadow var(--motion-slow);
    }
    @media (hover: hover) {
      .tool:hover,
      .tools :global(.add-game > .icon-btn:hover) {
        transform: translateY(-2px);
      }
      .collage nav :global(.nav:not(.on):hover) {
        transform: translateY(-2px);
      }
    }
  }
  .palette {
    transform-origin: top right;
    top: calc(var(--safe-top) + 88px);
    right: var(--edge);
    box-sizing: border-box;
    width: min(520px, 100% - var(--edge) * 2);
    max-height: calc(100% - var(--safe-bottom) - var(--safe-top) - 100px);
    padding: clamp(13px, 3vw, 18px);
    overflow: auto;
    display: grid;
    gap: 16px;
  }
  .undo {
    bottom: calc(var(--safe-bottom) + 26px);
    left: 50%;
    translate: -50% 0;
    white-space: nowrap;
  }
  .inspector {
    position: fixed;
    left: 50%;
    top: calc(50% + (var(--safe-top) - var(--safe-bottom)) / 2);
    /* Keep percentage centering independent of the fly transform. */
    translate: -50% -50%;
    width: min(420px, 94vw);
    padding: 0;
  }
  .inspector-body {
    max-height: calc(92vh - var(--safe-top) - var(--safe-bottom));
    overflow: auto;
    scrollbar-width: none;
    border-radius: inherit;
    box-sizing: border-box;
    padding: 22px 20px 24px;
    display: flex;
    flex-direction: column;
    gap: 16px;
    --hero-height: 30vh;
  }
  .inspector-body::-webkit-scrollbar {
    display: none;
  }
  .inspector h2 {
    margin: 0;
    text-align: center;
    overflow-wrap: anywhere;
  }
  .tools {
    position: relative;
  }
  .commands {
    display: contents;
  }
  .collage .tools .search.overlay {
    position: absolute;
    inset: 0;
    width: 100%;
    z-index: 1;
  }
  @media (max-width: 1479px) {
    .collage .commands {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: inherit;
      width: 100%;
    }
    .collage .commands[inert] {
      opacity: 0;
    }
  }
  @media (prefers-reduced-motion: no-preference) {
    .collage .commands {
      transition: opacity var(--motion-base) ease;
    }
    .search.overlay input,
    .search.overlay button {
      animation: field-in var(--motion-slow) ease-out;
    }
    .drawer .search {
      animation: field-in var(--motion-slow) ease-out 0.08s both;
    }
    @keyframes field-in {
      from {
        opacity: 0;
        translate: -9px 0;
      }
    }
  }
  @media (max-width: 1220px) {
    .collage .play-tool .sort,
    .collage .play-tool .play-chev {
      display: none;
    }
    .collage .play-tool .play-icon {
      display: grid;
    }
    .collage .tool.play-tool {
      width: var(--tool-height);
      padding: 0;
    }
  }
  @media (max-width: 1020px) {
    .sort {
      display: none;
    }
    .play-tool .play-chev {
      display: none;
    }
    .play-tool .play-icon {
      display: grid;
    }
    .tool:has(.sort) {
      width: var(--tool-height);
      padding: 0;
    }
    .gallery-page {
      --tool-height: 40px;
      --edge: 16px;
    }
    header {
      padding-top: calc(var(--safe-top) + 12px);
    }
  }
  @media (max-width: 800px) {
    .gallery-page nav {
      order: 2;
      width: 100%;
      display: flex;
      justify-content: center;
    }
    header {
      row-gap: 12px;
    }
    .tools {
      gap: 5px;
    }
    .collage .tools,
    .drawer .tools {
      flex: 1;
    }
    .search {
      flex: 1;
    }

    .palette {
      top: calc(var(--safe-top) + 64px);
    }
    .showcase .tool.all {
      padding: 0 12px;
    }
  }
  @media (max-width: 610px) {
    .drawer .tools > .search {
      min-width: 80px;
      width: auto;
    }
    .drawer .tools {
      flex-wrap: nowrap;
    }
    .collage .tools {
      order: 1;
      width: 100%;
      justify-content: space-between;
    }

    .collage .commands {
      /* Seven controls including Add. Keep a second row available on
         exceptionally narrow split screens and devices with large insets. */
      flex-wrap: wrap;
      gap: 4px;
      --tool-height: clamp(36px, calc((100vw - 60px) / 7), 44px);
    }
    .collage .play-tool,
    .collage .refresh-tool {
      display: none;
    }
    .collage .arrange-tool .arrange-dot {
      display: block;
    }
    .collage header {
      padding-bottom: 10px;
    }
    .gallery-page {
      --tool-height: clamp(36px, 10vw, 42px);
    }
    .all small {
      display: none;
    }
    .tool.all {
      font-size: 13px;
    }
  }
  @media (max-width: 295px) {
    .collage .commands { justify-content: center; gap: 6px 10px; --tool-height: 42px; }
    .collage .tools .search.overlay { margin-block: auto; }
  }
  @media (max-width: 378px) {
    .all :global(svg) {
      display: none;
    }
    .gallery-page {
      --edge: 10px;
    }
  }
</style>
