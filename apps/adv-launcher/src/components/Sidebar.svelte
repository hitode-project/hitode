<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import LibraryFilters from "./LibraryFilters.svelte";
  import Icon from "./Icon.svelte";
  import { appearance } from "../lib/prefs.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { nav } from "../lib/nav.svelte";
  const floating = $derived(appearance.floatingLibrary || appearance.gallery);
  const route = $derived(nav.route);
  const inSettings = $derived(
    route.name === "settings" ||
    route.name === "play-accounts" ||
    route.name === "about" ||
    route.name === "advanced" ||
    route.name === "diagnostics" ||
    route.name === "reports" ||
    route.name === "appearance" ||
    route.name === "cards" ||
    route.name === "covers" ||
      route.name === "game-storage" ||
      route.name === "screenshot-storage" ||
      route.name === "save-storage" ||
      route.name === "save-sync" ||
      route.name === "wine-env" ||
      route.name === "gamepad" ||
      route.name === "subtitles" ||
      route.name === "radial",
  );
</script>

<nav class="side" class:floating class:nav-capsule={floating} aria-label={t("分类")}>
  <div class="drag" data-tauri-drag-region></div>
  <div class="navlabel">{t("游戏库")}</div>
  <LibraryFilters variant={floating ? "rail" : "list"} filter={route.name === "library" ? route.filter : undefined} />
  <div class="navlabel">{t("记录")}</div>
  <div class="rail-divider" aria-hidden="true"></div>
  <button class="nav" aria-label={t("游玩统计")} class:on={route.name === "stats"} aria-current={route.name === "stats" ? "page" : undefined} onclick={() => nav.go({ name: "stats" })}>
    <Icon name="chart" /><span>{floating ? t("统计") : t("游玩统计")}</span>
  </button>
  <div class="spacer"></div>
  <button
    class="nav settings-nav"
    aria-label={cloudSync.attentionTone !== "none" ? `${t("设置")} (${t("存档与同步")})` : t("设置")}
    title={cloudSync.attentionTone === "danger" ? t("凭据异常") : cloudSync.attentionTone === "warn" ? t("待上传") : undefined}
    class:on={inSettings}
    aria-current={inSettings ? "page" : undefined}
    onclick={() => nav.go({ name: "settings" })}
  >
    <Icon name="sliders" /><span>{t("设置")}</span>
    {#if cloudSync.attentionTone !== "none"}
      <span class="sync-dot" class:danger={cloudSync.attentionTone === "danger"} aria-hidden="true"></span>
    {/if}
  </button>
</nav>

<style>
  .side {
    position: relative;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
  }
  .side:not(.floating) {
    flex: 0 0 220px;
    gap: 2px;
    padding: 44px 12px 16px;
    background: var(--side);
    border-right: 1px solid var(--line);
  }
  .spacer {
    flex: 1;
  }
  .rail-divider {
    display: none;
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
  :global(:root[data-touch]) .side:not(.floating) :global(.nav) {
    height: 44px;
    font-size: 15px;
  }
  :global(:root[data-touch]) .drag {
    display: none;
  }
  .side:not(.floating) :global(.nav) { border-radius: 9px; height: 36px; }
  /* The floating rail sits beside the scroll area over the smooth canvas, so it
     keeps the shared glass fill and concentric radii without an idle blur pass. */
  .side.floating {
    align-self: center;
    flex: 0 0 74px;
    margin-left: calc(var(--safe-left, 0px) + 16px);
    max-height: calc(100% - 76px);
    overflow-y: auto;
    scrollbar-width: none;
    --nav-height: clamp(46px, 7.6vh, 54px);
    -webkit-backdrop-filter: none;
    backdrop-filter: none;
  }
  .side.floating::-webkit-scrollbar {
    display: none;
  }
  .floating .drag, .floating .navlabel, .floating .spacer { display: none; }
  .floating .rail-divider {
    display: block;
    flex: none;
    height: 1px;
    margin: 4px 12px;
    background: var(--line);
  }
  .floating .nav { flex: none; }
  .settings-nav { position: relative; }
  .sync-dot {
    position: absolute;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    right: 10px;
    top: 50%;
    transform: translateY(-50%);
    pointer-events: none;
  }
  .sync-dot.danger {
    background: var(--danger);
  }
  .floating .sync-dot {
    top: 8px;
    right: 12px;
    transform: none;
  }
  @media (max-width: 680px) {
    .side:not(.floating) .sync-dot {
      top: 7px;
      right: 7px;
      transform: none;
    }
  }
  @media (max-width: 900px) {
    .side:not(.floating) { flex-basis: 162px; }
  }
  @media (max-width: 680px) {
    .side:not(.floating) { flex-basis: 56px; padding-inline: 6px; }
    .side:not(.floating) :global(.nav) { justify-content: center; }
    .side:not(.floating) .navlabel, .side:not(.floating) :global(.nav span) { display: none; }
    .side.floating { flex-basis: 68px; margin-left: 8px; }
  }
</style>
