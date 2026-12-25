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
  import { nav } from "../lib/nav.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { textLang } from "../lib/text-lang";

  let { gameId }: { gameId: string } = $props();

  const immersiveStage = new MediaQuery(IMMERSIVE_STAGE_MEDIA);
  const game = $derived(library.get(gameId));
  const rawCover = $derived(
    game
      ? (appearance.skin.layout === "immersive" ? immersiveArtUrl(game, immersiveStage.current) : game.coverUrl)
      : undefined,
  );
  const coverUrl = $derived(game ? resolvedCoverUrl(game.id, rawCover) : undefined);
  const flow = new LaunchFlow(() => gameId);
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
    <ReportBackdrop coverUrl={game?.coverUrl} cover={game?.cover ?? "cv1"} bloom />
  {/if}

  <div class="body scroll">
    {#if game}
      <div class="cv" data-cover={game.id}><div class="art {game.cover}" style:background-size="cover" style:background-position="center" style:background-image={coverUrl ? `url("${coverUrl}")` : undefined} class:blur={game.nsfw && prefs.blurAdult && !library.revealed[game.id]}></div></div>
      <h1 lang={textLang(game.title)} data-title={game.id}>{game.title}</h1>

      {#if flow.view === "prepare"}
        <div class="state fade">
          <div class="msg">{t("正在启动")}</div>
          <div class="track" role="progressbar" aria-label={t("正在启动")} style="margin-top: 32px"><span class="fill"></span></div>
          <div style="margin-top: 36px"><button class="btn quiet" onclick={() => flow.cancel()}>{t("取消")}</button></div>
        </div>
      {:else if flow.recovery === "component" && flow.recovering}
        <div class="state fade">
          <div class="msg">{t("正在安装运行库")}</div>
          <div class="track" role="progressbar" aria-label={t("正在安装运行库")} style="margin-top: 32px"><span class="fill"></span></div>
        </div>
      {:else if flow.recovery === "component"}
        <div class="state fade">
          <div class="msg">{flow.reason}</div>
          <div class="hint">{t("从微软官方获取并安装到共享环境，所有游戏只需一次。")}</div>
          {#if flow.installError}<div class="mono why">{flow.installError}</div>{/if}
          <div class="acts">
            <button class="btn primary" onclick={() => flow.installComponent()}>{t("安装并启动")}</button>
            <button class="btn quiet" onclick={() => flow.importComponent()}>{t("从本地导入…")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
        </div>
      {:else if flow.recovery === "sync-conflict" || flow.recovery === "sync-compat"}
        <div class="state fade">
          <SyncConflictPanel
            conflict={flow.syncConflict}
            compat={flow.syncCompat}
            forLaunch
            oneOnly={flow.networkSaves}
            busy={flow.recovering}
            error={flow.installError}
            onResolveConflict={(res) => flow.resolveSyncConflict(res)}
            onResolveCompat={(res) => flow.resolveSyncCompat(res)}
            onCancel={() => nav.back()}
          />
        </div>
      {:else if flow.recovery === "sync-error"}
        <div class="state fade">
          <div class="msg">{flow.reason}</div>
          <div class="hint">{t("同步凭据、加密口令或云端仓库状态异常，仍可先使用本机存档启动。")}</div>
          {#if flow.installError}<div class="mono why">{flow.installError}</div>{/if}
          <div class="acts">
            <button class="btn primary" onclick={() => flow.launchWithoutSync()}>{t("使用本机存档启动")}</button>
            <button class="btn quiet" onclick={() => flow.openSyncSettings()}>{t("存档同步设置…")}</button>
            <button class="btn quiet" onclick={() => flow.retry()}>{t("再试一次")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
        </div>
      {:else if flow.recovery === "save-tx"}
        <div class="state fade">
          <div class="msg">{flow.reason}</div>
          <div class="hint">{t("原存档已安全备份，恢复后即可继续。")}</div>
          {#if flow.installError}<div class="mono why">{flow.installError}</div>{/if}
          <div class="acts">
            <button class="btn primary" disabled={flow.recovering} onclick={() => void flow.recoverSaveTx("rollback")}>{t("回滚原存档")}</button>
            <button class="btn quiet" disabled={flow.recovering} onclick={() => void flow.recoverSaveTx("retry")}>{t("继续完成")}</button>
            <button class="btn quiet" onclick={() => flow.openSavesPage()}>{t("存档…")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
        </div>
      {:else if flow.recovery === "registry" && flow.registryFile}
        <div class="state fade">
          <div class="msg">{flow.reason}</div>
          <div class="hint">{t("目录中发现 {0}，首次运行前可能需要先执行。", flow.registryFile)}</div>
          <div class="acts">
            <button class="btn primary" onclick={() => flow.openRunPage()}>{t("脚本与注册表…")}</button>
            <button class="btn quiet" onclick={() => flow.retry()}>{t("再试一次")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
        </div>
      {:else if flow.recovery}
        <div class="state">
          <div class="msg">{flow.reason}</div>
          <div class="acts">
            <button class="btn primary" disabled={flow.recovering} onclick={() => flow.recoverFolder()}>
              {t(flow.recovery === "permission" ? "去授权" : flow.recovery === "missing" ? "重新定位…" : "重新选择文件夹…")}
            </button>
            <button class="btn quiet" onclick={() => flow.report()}>{t("报告问题…")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
        </div>
      {:else if flow.view === "failed"}
        <div class="state fade">
          <div class="msg">{t("游戏已停止")}</div>
          <div class="mono why">{flow.reason}</div>
          {#if flow.registryFile}
            <div class="hint">{t("目录中发现 {0}，首次运行前可能需要先执行。", flow.registryFile)}</div>
          {/if}
          <div class="acts">
            <button class="btn primary" onclick={() => flow.retry()}>{t("再试一次")}</button>
            {#if flow.registryFile}
              <button class="btn quiet" onclick={() => flow.openRunPage()}>{t("脚本与注册表…")}</button>
            {/if}
            <button class="btn quiet" onclick={() => flow.changeExe()}>{t("此游戏的设置…")}</button>
            <button class="btn quiet" onclick={() => flow.report()}>{t("报告问题…")}</button>
            <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
          </div>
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
  }
  .msg {
    margin-top: 10px;
    font-size: 14px;
    color: var(--fg2);
  }
  .hint {
    margin-top: 8px;
    font-size: 13px;
    color: var(--fg3);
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
  /* The launch board's buttons are 40px tall. */
  .btn {
    box-sizing: border-box;
    display: flex;
    align-items: center;
    height: 40px;
    border-radius: 20px;
    font-size: 14px;
    white-space: nowrap;
  }
  .btn.primary {
    padding: 0 22px;
  }
  .btn.quiet {
    padding: 0 16px;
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
