<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";
  import { t } from "../lib/i18n.svelte";
  import LaunchBackdrop from "../components/LaunchBackdrop.svelte";
  import SyncConflictPanel from "../components/SyncConflictPanel.svelte";
  import { jit } from "../lib/jit.svelte";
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
  const blurred = $derived(!!game && game.nsfw && prefs.blurAdult && !library.revealed[game.id]);
</script>

<div class="launch" class:tinted bind:this={screen}>
  {#if tinted && game}
    <LaunchBackdrop {game} />
  {:else}
    <div class="bd {game?.cover ?? 'cv1'}" aria-hidden="true"></div>
    <div class="scrim" aria-hidden="true"></div>
  {/if}

  <div class="body">
    <div class="center">
      {#if game}
        <div class="cv" data-cover={game.id}><div class="art {game.cover}" style:background-size="cover" style:background-position="center" style:background-image={coverUrl ? `url("${coverUrl}")` : undefined} class:blur={blurred}></div></div>
        <h1 lang={textLang(game.title)} data-title={game.id}>{game.title}</h1>

        {#if flow.view === "prepare"}
          <div class="state fade">
            <div class="msg">{t("正在启动")}</div>
            <div class="track" role="progressbar" aria-label={t("正在启动")}><span class="fill"></span></div>
          </div>
        {:else if flow.view === "jit-wait"}
          <div class="state fade">
            <div class="msg">{t("正在启用 JIT")}</div>
            <div class="track" role="progressbar" aria-label={t("正在启用 JIT")}><span class="fill"></span></div>
            <div class="hint">{jit.note}</div>
          </div>
        {:else if flow.view === "jit"}
          <div class="state fade">
            <div class="msg">{jit.signingUnsupported ? t("当前签名不支持 JIT") : t("强烈建议启用 JIT")}</div>
            {#if jit.signingUnsupported || jit.status?.externalOnly}<div class="hint">{jit.note}</div>{/if}
            <div class="hint">{t("未启用时，这次游戏会全程以解释模式运行，速度会慢很多。")}</div>
            {#if !jit.signingUnsupported && !jit.status?.externalOnly && (jit.status?.error || jit.requestError)}<div class="chip mono">{jit.note}</div>{/if}
          </div>
        {:else if flow.recovery === "component" && flow.recovering}
          <div class="state fade">
            <div class="msg">{t("正在安装运行库")}</div>
            <div class="track" role="progressbar" aria-label={t("正在安装运行库")}><span class="fill"></span></div>
          </div>
        {:else if flow.recovery === "component"}
          <div class="state fade">
            <div class="msg">{flow.reason}</div>
            <div class="hint">{t("从微软官方获取并安装到共享环境，所有游戏只需一次。")}</div>
            {#if flow.installError}<div class="chip mono">{flow.installError}</div>{/if}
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
            {#if flow.installError}<div class="chip mono">{flow.installError}</div>{/if}
          </div>
        {:else if flow.recovery === "save-tx"}
          <div class="state fade">
            <div class="msg">{flow.reason}</div>
            <div class="hint">{t("原存档已安全备份，恢复后即可继续。")}</div>
            {#if flow.installError}<div class="chip mono">{flow.installError}</div>{/if}
          </div>
        {:else if flow.recovery === "registry" && flow.registryFile}
          <div class="state fade">
            <div class="msg">{flow.reason}</div>
            <div class="hint">{t("目录中发现 {0}，首次运行前可能需要先执行。", flow.registryFile)}</div>
          </div>
        {:else if flow.recovery === "permission"}
          <div class="state fade">
            <div class="msg">{flow.reason}</div>
          </div>
        {:else if flow.view === "failed"}
          <div class="state fade">
            <div class="msg">{t("游戏已停止")}</div>
            <div class="chip mono">{flow.reason}</div>
            {#if flow.registryFile}
              <div class="hint">{t("目录中发现 {0}，首次运行前可能需要先执行。", flow.registryFile)}</div>
            {/if}
          </div>
        {:else}
          <div class="state fade">
            <div class="msg">{t("暂不支持")}</div>
            <div class="chip mono">{flow.reason}</div>
          </div>
        {/if}
      {:else}
        <div class="msg">{t("找不到这个游戏")}</div>
      {/if}
    </div>

    {#if !game}
      <div class="acts"><button class="btn primary" onclick={() => nav.home()}>{t("返回")}</button></div>
    {:else if flow.view === "prepare"}
      <div class="acts fade"><button class="btn quiet" onclick={() => flow.cancel()}>{t("取消")}</button></div>
    {:else if flow.view === "jit-wait"}
      <div class="acts fade">
        <button class="btn quiet" onclick={() => flow.withoutJit()}>{t("不等了，直接开始")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.view === "jit"}
      <div class="acts fade">
        {#if !jit.signingUnsupported && jit.configured}
          <button class="btn primary" onclick={() => flow.enableJit()}>{t("启用 JIT")}</button>
        {:else if !jit.signingUnsupported}
          <button class="btn primary" onclick={() => nav.replace({ name: "settings" })}>{t("设置方法")}</button>
        {/if}
        <button class="btn quiet" onclick={() => flow.withoutJit()}>{t("仍然开始")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.recovery === "component" && flow.recovering}
      <div class="acts"></div>
    {:else if flow.recovery === "component"}
      <div class="acts fade">
        <button class="btn primary" onclick={() => flow.installComponent()}>{t("安装并启动")}</button>
        <button class="btn quiet" onclick={() => flow.importComponent()}>{t("从本地导入…")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.recovery === "sync-conflict" || flow.recovery === "sync-compat"}
      <div class="acts"></div>
    {:else if flow.recovery === "sync-error"}
      <div class="acts fade">
        <button class="btn primary" onclick={() => flow.launchWithoutSync()}>{t("使用本机存档启动")}</button>
        <button class="btn quiet" onclick={() => flow.openSyncSettings()}>{t("存档同步设置…")}</button>
        <button class="btn quiet" onclick={() => flow.retry()}>{t("再试一次")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.recovery === "save-tx"}
      <div class="acts fade">
        <button class="btn primary" disabled={flow.recovering} onclick={() => void flow.recoverSaveTx("rollback")}>{t("回滚原存档")}</button>
        <button class="btn quiet" disabled={flow.recovering} onclick={() => void flow.recoverSaveTx("retry")}>{t("继续完成")}</button>
        <button class="btn quiet" onclick={() => flow.openSavesPage()}>{t("存档…")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.recovery === "registry" && flow.registryFile}
      <div class="acts fade">
        <button class="btn primary" onclick={() => flow.openRunPage()}>{t("脚本与注册表…")}</button>
        <button class="btn quiet" onclick={() => flow.retry()}>{t("再试一次")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.recovery}
      <div class="acts fade">
        <button class="btn primary" disabled={flow.recovering} onclick={() => flow.recoverFolder()}>
          {t(flow.recovery === "permission" ? "去授权" : flow.recovery === "missing" ? "重新定位…" : "重新选择文件夹…")}
        </button>
        <button class="btn quiet" onclick={() => flow.report()}>{t("报告问题…")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else if flow.view === "failed"}
      <div class="acts fade">
        <button class="btn primary" onclick={() => flow.retry()}>{t("再试一次")}</button>
        {#if flow.registryFile}
          <button class="btn quiet" onclick={() => flow.openRunPage()}>{t("脚本与注册表…")}</button>
        {/if}
        <button class="btn quiet" onclick={() => flow.changeExe()}>{t("此游戏的设置…")}</button>
        <button class="btn quiet" onclick={() => flow.report()}>{t("报告问题…")}</button>
        <button class="btn quiet" onclick={() => nav.back()}>{t("返回")}</button>
      </div>
    {:else}
      <div class="acts fade">
        <button class="btn primary" onclick={() => nav.back()}>{t("返回")}</button>
        <button class="btn quiet" onclick={() => flow.changeExe()}>{t("更换主程序")}</button>
      </div>
    {/if}
  </div>
</div>

<style>
  .launch {
    position: relative;
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    background: var(--bg);
    color: var(--fg);
  }
  .bd {
    position: absolute;
    left: -30%;
    right: -30%;
    top: -10%;
    height: 620px;
    filter: blur(70px) saturate(1.1);
    opacity: 0.6;
    animation: bloom 0.9s var(--ease-glide) both;
  }
  @keyframes bloom {
    from { opacity: 0; transform: scale(0.6); }
  }
  .scrim {
    position: absolute;
    inset: 0;
    background: linear-gradient(180deg, rgba(244, 244, 242, 0.25) 0%, rgba(244, 244, 242, 0.75) 40%, #f4f4f2 70%);
  }
  :global(:root[data-theme="dark"]) .scrim {
    background: linear-gradient(180deg, rgba(20, 20, 21, 0.2) 0%, rgba(20, 20, 21, 0.75) 40%, #141415 70%);
  }
  .body {
    position: relative;
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
    box-sizing: border-box;
    padding: var(--safe-top) max(24px, var(--safe-right)) max(var(--safe-bottom), 16px) max(24px, var(--safe-left));
    display: flex;
    flex-direction: column;
    scrollbar-width: none;
  }
  .body::-webkit-scrollbar {
    display: none;
  }
  .center {
    flex: 1 0 auto;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    padding: 24px 0;
  }
  .cv {
    position: relative;
    flex: 0 0 auto;
    width: 160px;
    aspect-ratio: 5 / 7;
    border-radius: 8px;
    overflow: hidden;
    box-shadow: 0 24px 48px rgba(0, 0, 0, 0.26), 0 0 0 1px var(--line);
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
    margin: 26px 0 0;
    font-size: 24px;
    line-height: 1.3;
    font-weight: 600;
  }
  .state {
    display: flex;
    flex-direction: column;
    align-items: center;
  }
  .msg {
    margin-top: 8px;
    font-size: 14px;
    color: var(--fg2);
  }
  .track {
    width: 200px;
    height: 3px;
    margin-top: 32px;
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
  .hint {
    margin-top: 12px;
    max-width: 280px;
    font-size: 12px;
    line-height: 1.5;
    text-align: center;
    color: var(--fg3);
  }
  .chip {
    margin-top: 18px;
    padding: 6px 12px;
    border-radius: 8px;
    background: var(--field);
    font-size: 12px;
    color: var(--fg2);
  }
  .acts {
    flex: 0 0 auto;
    display: flex;
    flex-direction: column;
    gap: 4px;
    /* A phone's width, centered on a tablet or an unfolded phone. */
    width: 100%;
    max-width: 420px;
    align-self: center;
  }
  /* The phone launch board's buttons: a 50px primary and 48px quiet rows. */
  .btn.primary {
    height: 50px;
    border-radius: 25px;
    font-size: 16px;
  }
  .btn.quiet {
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
    height: 48px;
    padding: 0;
    border-radius: 24px;
    font-size: 15px;
  }
  .btn.quiet:hover {
    background: none;
  }
  .btn.quiet:active {
    background: var(--hover);
  }
  .btn:focus-visible {
    outline: 2px solid var(--fg);
    outline-offset: 2px;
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
    }
    to {
      opacity: 1;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .bd,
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
