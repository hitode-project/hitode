<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";
  import { t } from "../lib/i18n.svelte";
  import ReportBackdrop from "../components/ReportBackdrop.svelte";
  import LaunchBackdrop from "../components/LaunchBackdrop.svelte";
  import SyncConflictPanel from "../components/SyncConflictPanel.svelte";
  import { LaunchFlow } from "../lib/launch.svelte";
  import { library } from "../lib/library.svelte";
  import { dissolve } from "../lib/cover-flight";
  import { IMMERSIVE_STAGE_MEDIA, immersiveArtUrl } from "../lib/cover-light";
  import { resolvedCoverUrl } from "../lib/cover-upscale.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { nav } from "../lib/nav.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { textLang } from "../lib/text-lang";

  let { gameId, skipSync, exe }: { gameId: string; skipSync: boolean; exe: string | undefined } = $props();

  const immersiveStage = new MediaQuery(IMMERSIVE_STAGE_MEDIA);
  const game = $derived(library.get(gameId));
  const rawCover = $derived(
    game
      ? (appearance.skin.layout === "immersive" ? immersiveArtUrl(game, immersiveStage.current) : game.coverUrl)
      : undefined,
  );
  const coverUrl = $derived(game ? resolvedCoverUrl(game.id, rawCover) : undefined);
  const flow = new LaunchFlow(() => gameId, () => skipSync, () => exe);
  const tinted = $derived(appearance.skin.layout !== "split");

  let screen = $state<HTMLElement>();
  $effect(() => {
    const node = screen;
    // While an effect is torn down, state still reads as it was.
    return () => queueMicrotask(() => { if (node && nav.route.name === "game") dissolve(node); });
  });
</script>

<div class="launch" class:tinted bind:this={screen}>
  {#if tinted && game}
    <LaunchBackdrop {game} />
  {:else}
    <ReportBackdrop coverUrl={game?.coverUrl} cover={game?.cover ?? "cv1 scene3"} bloom />
  {/if}

  <div class="body scroll">
    {#if game}
      <div class="cv" data-cover={game.id}><div class="art {game.cover}" style:background-size="cover" style:background-position="center" style:background-image={coverUrl ? `url("${coverUrl}")` : undefined} class:blur={game.nsfw && prefs.blurAdult && !library.revealed[game.id]}></div></div>
      <h1 lang={textLang(game.title)} data-title={game.id}>{game.title}</h1>

      {#if flow.view === "prepare"}
        <div class="state fade">
          {#if flow.syncedNotice !== null}
            {@const syncText = flow.syncedNotice ? t("已载入来自「{0}」的同步存档", flow.syncedNotice) : t("已载入同步存档")}
            <div class="sync-notice" role="status" aria-live="polite" title={syncText}>
              <span class="sync-dot" aria-hidden="true"></span>
              <span class="sync-text">{syncText}</span>
            </div>
          {:else}
            <div class="msg">{t("正在启动")}</div>
          {/if}
          <div class="track" role="progressbar" aria-label={t("正在启动")} style="margin-top: 32px"><span class="fill"></span></div>
          <div style="margin-top: 36px"><button class="btn quiet" onclick={() => flow.cancel()}>{t("取消")}</button></div>
        </div>
      {:else if flow.view === "conflict"}
        <div class="state fade">
          <SyncConflictPanel
            conflict={flow.syncConflict}
            compat={flow.syncCompat}
            forLaunch
            oneOnly={flow.networkSaves}
            busy={flow.recovering}
            error={flow.syncError}
            onResolveConflict={(res) => flow.resolveSyncConflict(res)}
            onResolveCompat={(res) => flow.resolveSyncCompat(res)}
            onCancel={() => nav.back()}
          />
          {#if cloudSync.enabled}
            <button class="btn quiet" disabled={flow.recovering}
              onclick={() => nav.replace({ name: "save-sync" }, { browseCloud: true })}>{t("浏览云端存档（解密导出 ZIP）…")}</button>
          {/if}
        </div>
      {:else}
        <div class="state fade">
          <div class="msg">{t("暂不支持")}</div>
          <div class="mono why">{flow.reason}</div>
          <div class="acts">
            <button class="btn primary" onclick={() => nav.back()}>{t("返回")}</button>
            <button class="btn quiet" onclick={() => flow.changeExe()}>{t("更换主程序")}</button>
          </div>
        </div>
      {/if}
    {:else}
      <div class="state">
        <div class="msg">{t("找不到这个游戏")}</div>
        <div class="acts"><button class="btn primary" onclick={() => nav.home()}>{t("返回")}</button></div>
      </div>
    {/if}
  </div>
</div>

<style>
  .launch {
    position: relative;
    height: 100%;
    overflow: clip;
    background: var(--bg);
    color: var(--fg);
  }
  .body {
    position: relative;
    height: 100%;
    overflow: auto;
    box-sizing: border-box;
    padding: 48px 24px;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
  }
  .cv {
    position: relative;
    flex: 0 0 auto;
    width: 132px;
    aspect-ratio: 5 / 7;
    border-radius: 8px;
    overflow: hidden;
    box-shadow: 0 24px 48px rgba(0, 0, 0, 0.24), 0 0 0 1px var(--line);
  }
  .art {
    position: absolute;
    inset: 0;
  }
  .art.blur {
    filter: blur(16px) saturate(0.8);
    transform: scale(1.25);
  }
  h1 {
    margin: 28px 0 0;
    font-size: 26px;
    line-height: 1.3;
    font-weight: 600;
    letter-spacing: -0.005em;
  }
  .state {
    display: flex;
    flex-direction: column;
    align-items: center;
    max-width: 100%;
  }
  .msg {
    margin-top: 10px;
    font-size: 14px;
    color: var(--fg2);
  }
  .sync-notice {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: var(--inline-gap);
    max-width: min(28rem, calc(100vw - 48px));
    box-sizing: border-box;
    margin-top: 10px;
    padding: var(--label-gap) var(--action-padding);
    border-radius: calc(var(--control-height) / 2);
    background: var(--pop);
    color: var(--fg);
    border: 1px solid var(--line);
    box-shadow: 0 8px 20px rgba(0, 0, 0, 0.12), 0 1px 4px rgba(0, 0, 0, 0.05);
    font-size: var(--text-caption);
    line-height: 1.4;
    text-align: start;
  }
  .sync-dot {
    flex: 0 0 auto;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--ok);
  }
  .sync-text {
    min-width: 0;
    overflow: hidden;
    display: -webkit-box;
    -webkit-line-clamp: 2;
    -webkit-box-orient: vertical;
    line-clamp: 2;
    overflow-wrap: anywhere;
  }
  .why {
    margin-top: 20px;
    padding: 6px 12px;
    border-radius: 8px;
    background: var(--field);
    font-size: 12px;
    color: var(--fg2);
  }
  .acts {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
    justify-content: center;
    margin-top: 36px;
  }
  /* The launch board's buttons use shared pill tokens and wrap cleanly across locales. */
  .btn {
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-height: var(--action-height);
    height: auto;
    padding: 6px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--text-lead);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
    max-width: 100%;
  }
  .btn.primary {
    padding-inline: 22px;
  }
  .btn.quiet {
    padding-inline: 16px;
  }
  .track {
    width: 240px;
    height: 3px;
    border-radius: 2px;
    background: var(--field);
    overflow: hidden;
  }
  /* The host does not report preparation progress: an indeterminate bar. */
  .fill {
    display: block;
    width: 35%;
    height: 100%;
    background: var(--fg);
    animation: slide 1.2s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(290%);
    }
  }
  .fade {
    animation: fade var(--motion-medium) ease;
  }
  /* The words of the old screen are on their way out first. */
  :global(:root[data-motion="cover"]) .fade { animation-delay: 0.16s; animation-fill-mode: backwards; }
  /* Classic keeps its neutral ground. */
  .launch.tinted { --fg2: color-mix(in oklab, var(--fg) 84%, transparent); --fg3: color-mix(in oklab, var(--fg) 76%, transparent); --field: color-mix(in srgb, var(--fg) 13%, transparent); }
  .tinted .fill { background: var(--accent); }
  @keyframes fade {
    from {
      opacity: 0;
      transform: translateY(4px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .fade {
      animation: none;
    }
    .fill {
      animation: none;
      width: 100%;
      opacity: 0.4;
    }
  }
</style>
