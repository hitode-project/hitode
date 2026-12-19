<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import LibraryFilters from "./LibraryFilters.svelte";
  import Icon from "./Icon.svelte";
  import { LIBRARY_FILTERS, library } from "../lib/library.svelte";
  import { activeSkin } from "../lib/prefs.svelte";
  import { nav } from "../lib/nav.svelte";
  const floating = $derived(activeSkin().layout === "floating");
  const route = $derived(nav.route);
  const inSettings = $derived(
    route.name === "settings" ||
      route.name === "game-storage" ||
      route.name === "screenshot-storage" ||
      route.name === "save-storage" ||
      route.name === "save-sync" ||
      route.name === "wine-env" ||
      route.name === "gamepad" ||
      route.name === "radial",
  );
</script>

<nav class="side" class:floating class:nav-capsule={floating} aria-label={t("分类")}>
  <div class="drag" data-tauri-drag-region></div>
  <div class="navlabel">{t("游戏库")}</div>
  {#if floating}
    <LibraryFilters vertical filter={route.name === "library" ? route.filter : undefined} onselect={(filter) => nav.home(filter)} />
  {:else}
    {#each LIBRARY_FILTERS as f (f.filter)}
      {@const count = library.count(f.filter)}
      <button
        class="nav" aria-label={t(f.label) + " " + count}
        class:on={route.name === "library" && route.filter === f.filter}
        aria-current={route.name === "library" && route.filter === f.filter ? "page" : undefined}
        onclick={() => nav.home(f.filter)}
      >
        <Icon name={f.icon} />
        <span>{t(f.label)}</span><span class="n">{count}</span>
      </button>
    {/each}
  {/if}
  <div class="navlabel">{t("记录")}</div>
  <button class="nav" aria-label={t("游玩统计")} class:on={route.name === "stats"} aria-current={route.name === "stats" ? "page" : undefined} onclick={() => nav.go({ name: "stats" })}>
    <Icon name="chart" /><span>{floating ? t("统计") : t("游玩统计")}</span>
  </button>
  <div style="flex: 1"></div>
  <button class="nav" aria-label={t("设置")} class:on={inSettings} aria-current={inSettings ? "page" : undefined} onclick={() => nav.go({ name: "settings" })}>
    <Icon name="sliders" /><span>{t("设置")}</span>
  </button>
</nav>

<style>
  .side {
    position: relative;
    flex: 0 0 220px;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 44px 12px 16px;
    background: var(--side);
    border-right: 1px solid var(--line);
  }
  /* Room for the macOS traffic lights; the window is dragged from here. */
  .drag {
    position: absolute;
    inset: 0 0 auto 0;
    height: 40px;
  }
  /* Touch has no traffic lights or window to drag, only the status bar. */
  :global(:root[data-touch]) .side:not(.floating) {
    padding: calc(var(--safe-top) + 16px) 12px calc(var(--safe-bottom) + 16px) calc(var(--safe-left) + 12px);
  }
  /* Finger-sized rows, whichever page sits beside the sidebar. */
  :global(:root[data-touch]) .side:not(.floating) .nav {
    height: 44px;
    font-size: 15px;
  }
  :global(:root[data-touch]) .drag {
    display: none;
  }
  .side:not(.floating) .nav { border-radius: 9px; height: 36px; }
  .side.floating {
    align-self: center;
    flex: 0 0 86px;
    margin-left: calc(var(--safe-left, 0px) + 18px);
    max-height: calc(100% - 88px);
    overflow-y: auto;
    scrollbar-width: none;
  }
  .floating .drag, .floating .navlabel, .floating .n { display: none; }
  .floating .nav { flex: none; }
  .floating .navlabel + .nav { margin-top: 12px; }
  @media (max-width: 900px) {
    .side:not(.floating) { flex-basis: 162px; }
  }
  @media (max-width: 680px) {
    .side:not(.floating) { flex-basis: 56px; padding-inline: 6px; }
    .side:not(.floating) .nav { justify-content: center; }
    .side:not(.floating) .navlabel, .side:not(.floating) .nav span { display: none; }
    .side.floating { flex-basis: 72px; margin-left: 8px; }
  }
</style>
