<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { device } from "../lib/device.svelte";
  import type { Snippet } from "svelte";
  import { androidStorage, permissionBlocked } from "../lib/android-access.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { runs } from "../lib/launch.svelte";
  import { cloudSync, lanSync } from "../lib/save-sync.svelte";
  import { popStar } from "../lib/star";
  import type { Game } from "../lib/types";
  import Icon from "./Icon.svelte";

  let { game, phone = false, variant = "row", children }: {
    game: Game; phone?: boolean; variant?: "row" | "immersive" | "collage"; children: Snippet;
  } = $props();
  const unlinked = $derived(game.offline === "unlinked");
  const blocked = $derived(!unlinked && permissionBlocked(game));
  const iconSize = $derived(phone ? 18 : 16);
  const pendingCloud = $derived(cloudSync.pendingFor(game.id));

  function openReview() {
    library.focus = game.id;
    nav.go({ name: "game-review", gameId: game.id });
  }
</script>

{#if variant !== "collage" && (game.offline || blocked)}
  <div class="notice" class:phone role="status" style="margin-top: 22px">
    <Icon name={blocked ? "shield" : game.offline === "disk" ? "disk" : "folder-question"} />
    <div style="min-width: 0">
      <div style="color: var(--fg); font-weight: 500">
        {unlinked ? t("尚未关联本机游戏文件夹") : blocked ? t("需要文件访问权限") : game.offline === "disk" ? t("所在磁盘未连接") : t("找不到文件夹")}
      </div>
      <div class="mono" style="margin-top: 2px">{displayWinPath(game.path)}</div>
      {#if library.relocateError?.id === game.id}<div style="margin-top: 6px">{library.relocateError.message}</div>{/if}
    </div>
  </div>
{/if}

<div class="game-actions" class:immersive={variant === "immersive"} class:collage={variant === "collage"} class:phone class:tight={game.offline || blocked}>
  {#if blocked}
    <button class="primary" data-pad-default disabled={androidStorage.busy} onclick={() => void androidStorage.request()}>
      <span>{t("去授权")}</span>
      <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 4h6v6M12 4l-7.5 7.5"></path></svg>
    </button>
  {:else if unlinked || game.offline === "missing"}
    <button class="primary" data-pad-default disabled={library.relocating === game.id} onclick={() => void library.relocate(game.id)}>
      <Icon name="folder" size={phone ? 16 : 15} stroke={1.5} />
      <span>{library.relocating === game.id && library.relocateStatus ? library.relocateStatus : unlinked ? t("关联本机文件夹…") : t("重新定位…")}</span>
    </button>
  {:else if device.nativeLaunch && runs.running === game.id}
    <button class="primary" disabled>{t("正在运行")}</button>
  {:else if device.canLaunch}
    <button
      class="primary"
      data-pad-default
      aria-disabled={game.offline === "disk" ? "true" : undefined}
      onclick={() => game.offline === null && nav.go({ name: "launch", gameId: game.id })}
    >
      <Icon name="play" size={phone ? 15 : 14} />
      <span>{game.lastPlayed === null ? t("开始游戏") : t("继续游戏")}</span>
    </button>
  {/if}
  {#if unlinked && cloudSync.enabled}
    <button class="ghost saves" aria-label={t("浏览存档…")} title={t("浏览存档…")}
      onclick={() => nav.go({ name: "save-sync" }, { browseCloud: true })}>
      <Icon name="disk" /><span>{t("浏览存档…")}</span>
    </button>
  {:else if unlinked && !device.windowsNative && device.saveSync}
    <button class="ghost saves" aria-label={t("从已配对电脑获取…")} title={t("从已配对电脑获取…")}
      onclick={() => {
        const peer = lanSync.computers[0];
        if (peer) nav.go({ name: "network" }, { receivePeer: peer.deviceId });
        else nav.go({ name: "save-sync" }, { onboarding: true });
      }}>
      <Icon name="folder" /><span>{t("从已配对电脑获取…")}</span>
    </button>
  {:else if !unlinked && variant === "immersive" && device.saveSets}
    <button class="ghost saves" aria-label={t("存档")} title={t("存档")}
      onclick={() => { library.focus = game.id; nav.go({ name: "game-saves", gameId: game.id }); }}>
      <Icon name="disk" /><span>{t("存档")}</span>
      {#if pendingCloud}
        <span
          class="sync-dot"
          class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
          aria-hidden="true"
        ></span>
      {/if}
    </button>
  {/if}
  {#if variant === "immersive"}
    <button class="ghost review" aria-label={t("游玩记录与评价")} title={t("游玩记录与评价")}
      onclick={openReview}>
      <Icon name="review" size={17} /><span>{t("记录与评价")}</span>
    </button>
  {/if}
  <button
    class="ghost fav"
    class:on={game.favorite}
    aria-label={t("收藏")}
    aria-pressed={game.favorite}
    title={t("收藏")}
    onclick={(event) => {
      popStar(event.currentTarget.querySelector("svg"), !game.favorite);
      void library.toggleFavorite(game.id);
    }}
  >
    <svg width={iconSize} height={iconSize} viewBox="0 0 16 16" fill="currentColor" fill-opacity={game.favorite ? 1 : 0} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.7 3.9L8 11l-3.4 1.9.7-3.9L2.4 6.3l3.9-.5z"></path></svg>
    {#if variant === "immersive"}<span>{t("收藏")}</span>{/if}
  </button>
  <button
    class="ghost settings"
    aria-label={t("此游戏的设置")}
    title={t("此游戏的设置")}
    onclick={() => { library.focus = game.id; nav.go({ name: "game-settings", gameId: game.id }); }}
  >
    <Icon name="sliders" size={iconSize} />
    {#if variant === "immersive"}<span>{t("此游戏的设置")}</span>{/if}
  </button>
  {@render children()}
</div>
{#if variant === "row"}
  <button class="review-link" class:phone onclick={openReview}>
    <Icon name="review" size={17} />
    <span>{t("游玩记录与评价")}</span>
    <Icon name="chevron-right" size={15} />
  </button>
{/if}

<style>
  .review-link {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    min-height: 42px;
    margin-top: 10px;
    padding: 8px 15px;
    border-radius: var(--radius-control);
    color: var(--accent);
    background: var(--field);
    font-size: 14px;
    font-weight: 500;
    cursor: pointer;
  }
  .review-link span { flex: 1; overflow-wrap: anywhere; }
  .review-link.phone { min-height: 46px; font-size: 15px; }
  :global([data-panels="cards"]) .review-link { border-radius: 24px; }
  :global(.inspector-body) .review-link { margin-top: 0; }
  .review-link:hover { background: color-mix(in srgb, var(--accent) 15%, transparent); }
  .review-link:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .notice.phone { border-radius: 14px; font-size: 14px; line-height: 20px; }
  .game-actions { margin-top: 22px; }
  .game-actions.phone { margin-top: 26px; }
  .game-actions.tight, :global([data-layout="floating"]) .game-actions { margin-top: 12px; }
  .game-actions .primary { font-size: var(--text-body); }
  .game-actions:not(.immersive) .saves > span { display: none; }
  .saves { position: relative; }
  .saves .sync-dot {
    position: absolute;
    top: 7px;
    right: 7px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    pointer-events: none;
  }
  .saves .sync-dot.danger {
    background: var(--danger);
  }
  .fav svg { overflow: visible; transition: fill-opacity var(--motion-fast) ease; }
  .phone .primary { min-height: var(--action-height-lg); border-radius: var(--radius-pill); font-size: var(--text-lead); }
  .phone :global(.ghost) { flex: none; width: var(--action-height-lg); height: var(--action-height-lg); border-radius: var(--radius-pill); }
  :global([data-layout="floating"]) .game-actions.phone { margin-top: 18px; }
  @media (max-height: 540px) and (min-width: 540px) {
    .game-actions.phone { margin-top: 0; }
  }
</style>
