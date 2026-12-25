<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { headerGap } from "../lib/header-gap";
  import { library } from "../lib/library.svelte";
  import type { Game } from "../lib/types";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  let { game, blend = false, immersive = false, ontint, onart }: {
    game: Game;
    blend?: boolean;
    immersive?: boolean;
    ontint?: (hue: number | undefined) => void;
    onart?: (image: HTMLImageElement | undefined) => void;
  } = $props();
</script>

<Cover {game} hero {immersive} upscale {blend} {ontint} {onart}>
  {#snippet children({ hidden })}
    {#if hidden}
      <button class="reveal" onclick={() => (library.revealed[game.id] = true)} aria-label={t("显示封面")}>
        <Icon name="eye" size={14} stroke={1.5} /><span>{t("显示")}</span>
      </button>
    {:else if game.nsfw && library.revealed[game.id]}
      <button class="rehide" {@attach headerGap} onclick={() => (library.revealed[game.id] = false)} aria-label={t("重新遮挡封面")}>
        <Icon name="eye-off" stroke={1.5} />
      </button>
    {/if}
  {/snippet}
</Cover>

<style>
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
  :global([data-layout="floating"][data-device="desktop"]) .rehide {
    left: 8px;
    right: auto;
  }
</style>
