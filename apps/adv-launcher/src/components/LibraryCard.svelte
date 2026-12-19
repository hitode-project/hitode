<script lang="ts">
  import type { HTMLButtonAttributes } from "svelte/elements";
  import { t } from "../lib/i18n.svelte";
  import type { CardSize } from "../lib/card-size.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { Game } from "../lib/types";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  interface Props extends Pick<HTMLButtonAttributes, "onclick" | "oncontextmenu" | "ondblclick" | "onfocus"> {
    game: Game;
    size: CardSize;
    blocked: boolean;
    selected?: boolean;
    phone?: boolean;
  }

  let { game, size, blocked, selected = false, phone = false, ...events }: Props = $props();
  const wide = $derived(game.coverUrl && size.wide.has(game.coverUrl));
  const status = $derived(game.offline === "disk" ? t("未连接") : blocked ? t("无权限") : t("找不到"));
</script>

<button
  class="card"
  data-id={game.id}
  data-wide={wide ? "" : undefined}
  style:grid-column={size.columns > 1 && wide ? "span 2" : undefined}
  class:on={selected}
  class:phone
  class:gone={prefs.dimOfflineCards && (game.offline !== null || blocked)}
  title={prefs.showCardTitles ? undefined : game.title}
  {...events}
  aria-label={game.offline === "disk"
    ? `${game.title}，${t("磁盘未连接")}`
    : blocked
      ? `${game.title}，${t("需要文件访问权限")}`
      : game.offline
        ? `${game.title}，${t("找不到文件夹")}`
        : game.title}
>
  <Cover {game} measure={size.measureCover}>
    {#snippet children({ hidden })}
      {#if hidden}<span class="veil">{t("已遮挡")}</span>{/if}
      {#if game.offline || blocked}
        <span class="badge" aria-hidden="true">
          <Icon name={blocked ? "shield" : "unlink"} size={12} stroke={1.6} />
          <span>{status}</span>
        </span>
      {/if}
    {/snippet}
  </Cover>
  {#if prefs.showCardTitles}
    <span class="names">
      <span class="ttl" lang="ja">{game.title}</span>
      {#if !phone && game.brand}<span class="sub" lang="ja">{game.brand}</span>{/if}
    </span>
  {/if}
</button>

<style>
  :global([data-touch]) .card { -webkit-touch-callout: none; user-select: none; }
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
  :global(.grid) .card:global(.lifted),
  :global(.grid) .card:global(.dragging) {
    scale: 1.04;
    opacity: 1;
  }
  .card:global(.lifted) :global(.cv),
  .card:global(.dragging) :global(.cv) {
    box-shadow: 0 0 0 1px var(--line), 0 18px 36px rgba(0, 0, 0, 0.26);
  }
  :global(.grid.arranging) .card {
    cursor: grabbing;
  }
  /*
   * A pinch (pinch-layout.ts) scales the cards whole: the titles and the labels
   * on the covers fade while it lasts and come back at their size once it rests.
   * The blur of a hidden cover is on the art and stays.
   */
  .names,
  .veil,
  .badge {
    transition: opacity 0.18s ease;
  }
  :global(.grid.pinching) .names,
  :global(.grid.pinching) .veil,
  :global(.grid.pinching) .badge {
    opacity: 0;
    transition-duration: 0.08s;
  }
  :global(.grid:not(.arranging)) .card:not(.on, .phone):hover :global(.cv) {
    transform: translateY(-2px);
    box-shadow: 0 0 0 1px var(--line), 0 8px 20px rgba(0, 0, 0, 0.12);
  }
  .card.on :global(.cv) {
    box-shadow: 0 0 0 2.5px var(--bg), 0 0 0 5px var(--accent);
  }
  .card:focus-visible :global(.cv) {
    outline: 2px solid var(--accent);
    outline-offset: 4px;
  }
  .names {
    /* Even height so rows stay uniform while arranging. */
    min-height: 38px;
    padding-inline: 2px;
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }
  .ttl {
    flex: 0 0 auto;
    font-size: 13px;
    font-weight: 600;
    line-height: 1.5;
    white-space: nowrap;
    color: var(--fg);
    overflow: hidden;
    text-overflow: ellipsis;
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

  :global([data-layout="floating"]) .card :global(.cv) { transition: transform .32s cubic-bezier(.2,1.5,.4,1), box-shadow .32s; }
  :global([data-layout="floating"]) :global(.grid:not(.arranging)) .card.on :global(.cv) {
    transform: translateY(-8px) scale(1.048);
    box-shadow: 0 0 0 4px var(--panel), 0 22px 32px -8px var(--art-shadow);
  }
  :global([data-layout="floating"]) :global(.grid:not(.arranging)) .card:not(.on, .phone):hover :global(.cv) {
    transform: translateY(-6px);
    box-shadow: 0 18px 26px -8px var(--art-shadow);
  }
  .card.phone { gap: 6px; }
  .phone .names { min-height: 3em; font-size: 12px; }
  .phone .ttl {
    font-size: 12px;
    font-weight: 500;
    white-space: normal;
    display: -webkit-box;
    line-clamp: 2;
    -webkit-line-clamp: 2;
    -webkit-box-orient: vertical;
    word-break: break-word;
  }
  .phone .badge, .phone .veil { font-size: 10px; padding: 2px 6px; }
  @media (prefers-reduced-motion: reduce) {
    .card, :global([data-layout="floating"]) .card :global(.cv),
    .names, .badge, .veil { transition: none; }
  }
</style>
