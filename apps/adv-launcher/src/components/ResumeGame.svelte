<script lang="ts">
  import { libraryOnly } from "../lib/bridge";
  import { MediaQuery } from "svelte/reactivity";
  import { fly } from "svelte/transition";
  import { lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { Game } from "../lib/types";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  let { game, visible, now, onexpand, scroller, ondismiss, phone = false, unavailable }: {
    game: Game;
    visible: boolean;
    scroller: HTMLElement | undefined;
    ondismiss: () => void;
    now: number;
    onexpand: (game: Game) => void;
    phone?: boolean;
    unavailable?: string | undefined;
  } = $props();
  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");
  const playLabel = $derived(game.lastPlayed === null ? t("开始游戏") : t("继续游戏"));

  // Wheel and touch gestures also work at the scroll limits. For keyboard,
  // controller and scrollbar scrolling, allow the grid's initial resize and
  // scroll restoration to settle before listening for position changes.
  $effect(() => {
    const grid = scroller;
    if (!visible || !grid) return;
    const dismiss = ondismiss;
    const touch = (event: TouchEvent) => { if (event.touches.length === 1) dismiss(); };
    const wheel = (event: WheelEvent) => { if (!event.ctrlKey && event.deltaY) dismiss(); };
    grid.addEventListener("wheel", wheel, { passive: true });
    grid.addEventListener("touchmove", touch, { passive: true });
    let frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => grid.addEventListener("scroll", dismiss, { once: true }));
    });
    return () => {
      cancelAnimationFrame(frame);
      grid.removeEventListener("wheel", wheel);
      grid.removeEventListener("touchmove", touch);
      grid.removeEventListener("scroll", dismiss);
    };
  });
</script>

<!-- Keep the exit local so leaving the library never holds its layout open. -->
{#if visible}
  <div class="mini" class:phone transition:fly={{ y: 16, duration: reduced.current ? 0 : 210 }}>
    <button class="expand" onclick={() => onexpand(game)} aria-label={t("展开详情") + " · " + game.title}>
      <Cover {game} style="width: 44px; flex: none; border-radius: 16px" />
      <span class="summary">
        <span class="ttl" lang="ja">{game.title}</span>
        <span class="sub">{(prefs.dimOfflineCards ? unavailable : undefined) ??
          lastPlayedLabel(game.lastPlayed, now) + " · " + playTimeLabel(game.playMinutes)}</span>
      </span>
    </button>
    {#if !libraryOnly && !unavailable}
      <button class="primary" aria-label={playLabel + (phone ? " · " + game.title : "")}
        onclick={() => nav.go({ name: "launch", gameId: game.id })}>
        <Icon name="play" />
      </button>
    {/if}
  </div>
{/if}

<style>
  .mini {
    z-index: 2;
    box-sizing: border-box;
    background: var(--glass-fill);
    box-shadow: var(--glass-shadow);
    -webkit-backdrop-filter: var(--glass-blur);
    backdrop-filter: var(--glass-blur);
    display: flex;
    align-items: center;
    position: absolute;
    right: 26px;
    bottom: 26px;
    padding: 6px 10px 6px 6px;
    gap: 14px;
    border-radius: 40px;
  }
  .expand {
    all: unset;
    min-width: 0;
    flex: 1;
    display: flex;
    align-items: center;
    gap: 12px;
    cursor: pointer;
    border-radius: 36px;
  }
  .expand:focus-visible { outline: 2px solid var(--accent); }
  .summary { display: flex; min-width: 0; flex-direction: column; max-width: 200px; }
  .mini .primary { flex: none; padding: 0; border-radius: 50%; width: 52px; height: 52px; box-shadow: var(--button-shadow); }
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
  .sub {
    font-size: 12px;
    line-height: 16px;
    color: var(--fg2);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .phone {
    right: calc(var(--safe-right) + 16px);
    bottom: calc(var(--safe-bottom) + 12px);
    width: min(360px, 100% - var(--safe-left) - var(--safe-right) - 32px);
    gap: 10px;
  }
  .phone .summary { max-width: none; }
  .phone .ttl { font-size: 15px; }
</style>
