<script lang="ts">
  import type { HTMLButtonAttributes } from "svelte/elements";
  import { t } from "../lib/i18n.svelte";
  import type { CardSize } from "../lib/card-size.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { Game } from "../lib/types";
  import { textLang } from "../lib/text-lang";
  import { withBadges } from "../lib/cover-badge-text";
  import Cover from "./Cover.svelte";
  import CoverBadges from "./CoverBadges.svelte";
  import Icon from "./Icon.svelte";

  interface Props extends Pick<HTMLButtonAttributes, "onclick" | "oncontextmenu" | "ondblclick" | "onfocus"> {
    game: Game;
    size: CardSize;
    blocked: boolean;
    selected?: boolean;
    phone?: boolean;
    lazy?: boolean;
    windowed?: boolean;
  }

  let { game, size, blocked, selected = false, phone = false, lazy = false, windowed = false, ...events }: Props = $props();
  const artUrl = $derived(game.coverUrl ?? game.immersiveUrl);
  const wide = $derived(artUrl && size.wide.has(artUrl));
  const dimmed = $derived(prefs.dimOfflineCards && (!!game.offline || blocked));
  const status = $derived(game.offline === "unlinked" ? t("未在本机") : game.offline === "disk" ? t("未连接") : blocked ? t("无权限") : t("找不到"));
</script>

<button
  class="card"
  data-id={game.id}
  data-wide={wide ? "" : undefined}
  style:grid-column={size.columns > 1 && wide ? "span 2" : undefined}
  class:on={selected}
  class:phone
  class:gone={dimmed}
  title={prefs.cardText === "hidden" ? game.title : undefined}
  {...events}
  aria-label={withBadges(game.offline === "unlinked"
    ? `${game.title} · ${status}`
    : game.offline === "disk"
    ? `${game.title}，${t("磁盘未连接")}`
    : blocked
      ? `${game.title}，${t("需要文件访问权限")}`
      : game.offline
        ? `${game.title}，${t("找不到文件夹")}`
        : game.title, game)}
>
  <Cover {game} {lazy} {windowed} scroller={size.scroller} measure={size.measureCover}>
    {#snippet children({ hidden })}
      <CoverBadges {game} small={phone} bottom={!(dimmed || game.offline === "unlinked")} />
      {#if hidden}<span class="veil cover-tag">{t("已遮挡")}</span>{/if}
      {#if dimmed || game.offline === "unlinked"}
        <span class="badge cover-tag" aria-hidden="true">
          <Icon name={blocked ? "shield" : "unlink"} size={12} stroke={1.6} />
          <span>{status}</span>
        </span>
      {/if}
    {/snippet}
  </Cover>
  {#if prefs.cardText !== "hidden"}
    <span class="names" style:text-align={prefs.cardText}>
      <span class="ttl" lang={textLang(game.title)}>{game.title}</span>
      {#if game.brand}<span class="sub" lang={textLang(game.brand)}>{game.brand}</span>{/if}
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
    gap: 10px;
    cursor: pointer;
    min-width: 0;
    contain: layout style;
    transition: scale 0.2s var(--ease-glide), opacity 0.2s ease;
  }
  .card > :global(.cv) {
    transform-origin: 0 0;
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
  @media (hover: hover) {
    :global(.grid:not(.arranging)) .card:not(.on, .phone):hover :global(.cv) {
      transform: translateY(-2px);
      box-shadow: 0 0 0 1px var(--line), 0 8px 20px rgba(0, 0, 0, 0.12);
    }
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
    min-height: 40px;
    padding-inline: 2px;
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
  }
  .ttl {
    flex: 0 0 auto;
    font-size: 14px;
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
  /* Keep the same caption height for every row during pinch and drag. */
  .phone.card { gap: 7px; }
  .phone .names {
    min-height: 54px;
    gap: 2px;
    padding-inline: 0;
  }
  .phone .ttl {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    white-space: normal;
    text-wrap: balance;
    overflow-wrap: anywhere;
    font-size: 13px;
    line-height: 18px;
  }
  .phone .sub { font-size: 11px; }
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
    font-size: 11px;
    line-height: 14px;
    white-space: nowrap;
  }

  :global([data-layout="floating"]) .card :global(.cv) { transition: transform .24s var(--ease-glide); }
  :global([data-layout="floating"]) :global(.grid:not(.arranging)) .card.on :global(.cv) {
    transform: translate3d(0, -7px, 0) scale(1.04);
    box-shadow: 0 0 0 3.5px var(--panel), 0 14px 38px 2px oklch(var(--glow) var(--glow-hue, var(--hue)) / .6);
    transition: transform .24s var(--ease-glide), box-shadow .24s ease;
  }
  :global([data-layout="floating"]) { --glow: .74 .15; }
  :global([data-layout="floating"][data-theme="dark"]) { --glow: .64 .17; }
  @media (hover: hover) {
    :global([data-layout="floating"]) :global(.grid:not(.arranging)) .card:not(.on, .phone):hover :global(.cv) {
      transform: translate3d(0, -5px, 0);
      box-shadow: 0 16px 24px -10px var(--art-shadow);
    }
  }
  .phone .badge, .phone .veil { font-size: 10px; padding: 2px 6px; }
  @media (prefers-reduced-motion: reduce) {
    .card,
    :global([data-layout="floating"]) .card :global(.cv),
    :global([data-layout="floating"]) :global(.grid:not(.arranging)) .card.on :global(.cv),
    .names, .badge, .veil { transition: none; }
  }
</style>
