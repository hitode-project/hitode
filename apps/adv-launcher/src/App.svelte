<script lang="ts">
  import { untrack } from "svelte";
  import { fly } from "svelte/transition";
  import { t, locale } from "./lib/i18n.svelte";
  import { call, onHostEvent, subscribeHost } from "./lib/bridge";
  import AndroidStorageBanner from "./components/AndroidStorageBanner.svelte";
  import Icon from "./components/Icon.svelte";
  import JitBanner from "./components/JitBanner.svelte";
  import MemoryNotice from "./components/MemoryNotice.svelte";
  import MetadataGuide from "./components/MetadataGuide.svelte";
  import UnsentNotice from "./components/UnsentNotice.svelte";
  import UpdateNotice from "./components/UpdateNotice.svelte";
  import ComponentPrompt from "./components/ComponentPrompt.svelte";
  import FolderChoice from "./components/FolderChoice.svelte";
  import GamepadHintBar from "./components/GamepadHintBar.svelte";
  import SelectSheet from "./components/SelectSheet.svelte";
  import Sidebar from "./components/Sidebar.svelte";
  import { androidStorage } from "./lib/android-access.svelte";
  import { registerSubtitleGames } from "./lib/fake-settings";
  import { device } from "./lib/device.svelte";
  import { jit } from "./lib/jit.svelte";
  import { LibraryView, library } from "./lib/library.svelte";
  import { runs } from "./lib/launch.svelte";
  import { startPortableSync } from "./lib/portable-sync.svelte";
  import { notice } from "./lib/notice.svelte";
  import { nav } from "./lib/nav.svelte";
  import { setGameActive, shown } from "./lib/overlay";
  import { releaseCoverHueMemory } from "./lib/cover-hue";
  import { skinAttributes } from "./lib/skins";
  import { appearance, prefs, savePrefs } from "./lib/prefs.svelte";
  import { playtimeTracking } from "./lib/play-sync.svelte";
  import { cloudSync, incomingPairing, lanSync, saveSetupProblem, startSyncCoordinator } from "./lib/save-sync.svelte";
  import { theme } from "./lib/theme.svelte";
  import { spatialNav } from "./lib/spatial-nav.svelte";
  import { updates } from "./lib/updates.svelte";
  import { motionMs } from "./lib/reduced-motion";
  import Game from "./pages/Game.svelte";
  import Gamepad from "./pages/Gamepad.svelte";
  import QuickControls from "./pages/QuickControls.svelte";
  import SubtitleSettings from "./pages/SubtitleSettings.svelte";
  import GameSaves from "./pages/GameSaves.svelte";
  import GameStorage from "./pages/GameStorage.svelte";
  import GameRun from "./pages/GameRun.svelte";
  import GameSettings from "./pages/GameSettings.svelte";
  import Import from "./pages/Import.svelte";
  import Install from "./pages/Install.svelte";
  import Launch from "./pages/Launch.svelte";
  import Library from "./pages/Library.svelte";
  import Network from "./pages/Network.svelte";
  import Recovery from "./pages/Recovery.svelte";
  import Report from "./pages/Report.svelte";
  import SaveStorage from "./pages/SaveStorage.svelte";
  import SaveSync from "./pages/SaveSync.svelte";
  import Scan from "./pages/Scan.svelte";
  import ScreenshotStorage from "./pages/ScreenshotStorage.svelte";
  import GalleryLibrary from "./pages/GalleryLibrary.svelte";
  import CoverManager from "./components/CoverManager.svelte";
  import SettingsAppearance from "./components/SettingsAppearance.svelte";
  import SettingsCards from "./components/SettingsCards.svelte";
  import Subpage from "./components/Subpage.svelte";
  import About from "./pages/About.svelte";
  import Advanced from "./pages/Advanced.svelte";
  import Diagnostics from "./pages/Diagnostics.svelte";
  import Reports from "./pages/Reports.svelte";
  import Settings from "./pages/Settings.svelte";
  import PlayAccounts from "./pages/PlayAccounts.svelte";
  import GameReview from "./pages/GameReview.svelte";
  import Stats from "./pages/Stats.svelte";
  import WineEnvironment from "./pages/WineEnvironment.svelte";
  import PhoneGameSettings from "./phone/GameSettings.svelte";
  import PhoneImport from "./phone/Import.svelte";
  import PhoneInstall from "./phone/Install.svelte";
  import PhoneLaunch from "./phone/Launch.svelte";
  import PhoneLibrary from "./phone/Library.svelte";
  import PhoneReport from "./phone/Report.svelte";
  import PhoneScan from "./phone/Scan.svelte";

  $effect(() => {
    if (device.platform !== "android" && device.platform !== "ios") return;
    const takeLink = async () => {
      const uri = await call<string | null>("save_sync_take_pairing_link", {}, null);
      if (uri) incomingPairing.uri = uri;
    };
    const listener = subscribeHost("pairing_link_ready", takeLink);
    void listener.ready.then(takeLink);
    return listener.close;
  });

  $effect(() => {
    if (!incomingPairing.uri || library.loading || runs.running) return;
    if (!["save-sync", "game", "launch"].includes(nav.route.name)) nav.go({ name: "save-sync" });
  });

  $effect(() => {
    if (!device.windowsNative || library.loading) return;
    const openSync = async () => {
      type Target = { kind: "saveSync" } | { kind: "gameSaves"; gameId: string };
      const target = await call<Target | null>("windows_take_sync_target", {}, null);
      if (!target) return;
      if (target.kind === "gameSaves" && library.get(target.gameId)) {
        nav.go({ name: "game-saves", gameId: target.gameId });
      } else nav.go({ name: "save-sync" });
    };
    const stop = onHostEvent("windows_open_sync", openSync);
    const checked = onHostEvent("windows_sync_checked", () => {
      void Promise.allSettled([cloudSync.refresh(), lanSync.refresh()]);
    });
    void openSync();
    return () => { stop(); checked(); };
  });

  $effect(() => {
    if (device.saveSync && !library.loading) registerSubtitleGames(library.games);
  });

  // A shortcut only selects a library entry. Use the regular launch page
  // so local settings, transaction recovery and sync conflicts still apply.
  $effect(() => {
    if (!device.windowsNative || library.loading) return;
    const launch = async () => {
      const gameId = await call<string | null>("windows_take_launch", {}, null);
      if (!gameId || !library.get(gameId)) return;
      if (runs.running !== null || nav.route.name === "launch") {
        notice.error = t("已有游戏正在启动或运行，请先关闭后再启动。");
        return;
      }
      nav.go({ name: "launch", gameId });
    };
    const stop = onHostEvent("windows_launch_requested", launch);
    void launch();
    return stop;
  });

  $effect(() => onHostEvent<string>("backup_failed", (error) => notice.error = saveSetupProblem(error) ?? error));
  $effect(() => onHostEvent<string | null>("edge_back", (edge) => {
    nav.requestBack(edge === "left" || edge === "right" ? edge : undefined);
  }));
  $effect(() => {
    const platform = device.platform;
    if (platform === "ios" || platform === "android") {
      const enabled = nav.canGoBack && (platform === "android" || nav.route.name !== "game");
      void call("set_launcher_back", { enabled }, null).catch(console.error);
    }
  });

  const route = $derived(nav.route);
  /** Screens drawn without the library sidebar. */
  const fullscreen = $derived(route.name === "launch" || route.name === "recovery" || route.name === "report");
  /**
   * Flows that keep the phone screens on touch at any width, so resizing the
   * window mid-flow restyles them instead of starting them over.
   */
  const flow = $derived(fullscreen || route.name === "scan" || route.name === "import");
  const phonePage = $derived(device.phone || (device.touch && flow));
  const gallery = $derived(route.name === "library" && appearance.gallery);
  const sidebar = $derived(!device.phone && !fullscreen && !gallery);

  $effect(() => {
    const root = document.documentElement;
    root.lang = locale() === "zh" ? "zh-CN" : locale();
    root.dataset.theme = theme.dark ? "dark" : "light";
    Object.assign(root.dataset, skinAttributes(appearance.skin, prefs.backdrop));
    root.dataset.accent = prefs.accent;
    root.dataset.screen = route.name;
    root.dataset.platform = device.platform;
    root.dataset.device = phonePage ? "phone" : "desktop";
    if (device.touch) root.dataset.touch = "";
    else delete root.dataset.touch;
    if (device.simulated) root.dataset.simulated = "";
  });

  $effect(() => {
    if (device.platform === "macos") void call("set_menu_language", { language: locale() }, null).catch(console.error);
  });

  $effect(() => {
    const inGame = route.name === "game";
    setGameActive(inGame);
    if (inGame) releaseCoverHueMemory();
  });
  $effect(() => {
    const onHide = () => {
      if (document.hidden) releaseCoverHueMemory();
    };
    document.addEventListener("visibilitychange", onHide);
    return () => document.removeEventListener("visibilitychange", onHide);
  });
  $effect(() => spatialNav.install());
  $effect(() => {
    if (!prefs.autoCheckUpdates || route.name !== "library") return;
    const check = () => {
      if (!document.hidden) untrack(() => void updates.check(true));
    };
    check();
    document.addEventListener("visibilitychange", check);
    return () => document.removeEventListener("visibilitychange", check);
  });
  // A game started before JIT is ready runs interpreted to its end.
  $effect(() => {
    if (jit.active) jit.start();
  });
  $effect(() => {
    if (device.platform === "android") void androidStorage.refresh();
  });
  let trackingQueue = Promise.resolve();
  $effect(() => {
    const enabled = prefs.trackPlayTime;
    void playtimeTracking.retry;
    trackingQueue = trackingQueue.then(async () => {
      if (prefs.trackPlayTime !== enabled || playtimeTracking.applied === enabled) return;
      const previous = playtimeTracking.applied;
      playtimeTracking.failedTarget = undefined;
      try {
        playtimeTracking.applied = await call("set_tracking", { enabled }, enabled);
      } catch (error) {
        console.error(error);
        const actual = await call<boolean>("set_tracking", { enabled: null }, enabled).catch(() => previous);
        playtimeTracking.applied = actual;
        if (prefs.trackPlayTime !== enabled || actual === enabled) return;
        playtimeTracking.failedTarget = enabled;
        if (actual !== undefined) {
          prefs.trackPlayTime = actual;
          savePrefs();
        }
      }
      if (previous !== playtimeTracking.applied) await library.refresh();
    });
  });
  const playing = () => nav.route.name === "game" || nav.route.name === "launch" || runs.running !== null;
  $effect(() => startSyncCoordinator(playing));
  $effect(() => {
    if (device.saveSync && !library.loading) return startPortableSync(playing);
  });
  $effect(() => {
    if (!notice.status) return;
    const timer = setTimeout(() => notice.status = "", 4000);
    return () => clearTimeout(timer);
  });
</script>

{#if jit.active && jit.memoryMissing && !prefs.memoryNoticeSeen}<MemoryNotice />
{:else if route.name === "library" && !prefs.sourcesAsked && library.games.length}<MetadataGuide />{/if}
{#if notice.error || notice.status}
  <div class="error-notice" role={notice.error ? "alert" : "status"} transition:fly={{ y: -12, duration: motionMs("base") }}>
    {#if notice.error}<span class="error-icon"><Icon name="warning" size={16} stroke={1.5} /></span>{/if}
    <span class="error-msg">{notice.error || notice.status}</span>
    <button type="button" class="quiet" onclick={() => { if (notice.error) notice.error = ""; else notice.status = ""; }}>{t("关闭")}</button>
  </div>
{/if}
{#if runs.saveHint}
  <div class="sync-toast save-hint" role="status" aria-live="polite" {@attach shown}>
    <span class="sync-toast-dot ok" aria-hidden="true"></span>
    <span class="sync-toast-msg ellipsis">
      {runs.saveHint.from ? t("已载入来自「{0}」的同步存档", runs.saveHint.from) : t("已载入同步存档")}
    </span>
  </div>
{:else if cloudSync.toast && route.name !== "game"}
  {@const toast = cloudSync.toast}
  <div
    class="sync-toast"
    role={toast.kind === "failed" || toast.kind === "conflict" ? "alert" : "status"}
    transition:fly={{ y: 14, duration: motionMs("base") }}
  >
    <span
      class="sync-toast-dot"
      class:uploading={toast.kind === "uploading"}
      class:ok={toast.kind === "succeeded"}
      class:warn={toast.kind === "failed" && toast.reason !== "auth"}
      class:danger={toast.kind === "conflict" || (toast.kind === "failed" && toast.reason === "auth")}
      aria-hidden="true"
    ></span>
    <span class="sync-toast-msg ellipsis">
      {#if toast.kind === "uploading"}
        {t("正在上传存档…")}
      {:else if toast.kind === "succeeded"}
        {t("云同步完成")}
      {:else if toast.kind === "conflict"}
        {t("检测到存档同步冲突")}
      {:else}
        {t("本机已保存，暂未上传")}
      {/if}
    </span>
    {#if toast.kind === "failed" && toast.reason === "auth"}
      <button
        type="button"
        class="quiet sync-toast-act"
        onclick={() => {
          cloudSync.dismissToast();
          nav.go({ name: "save-sync" });
        }}
      >
        {t("设置")}
      </button>
    {:else if toast.kind === "failed"}
      <button
        type="button"
        class="quiet sync-toast-act"
        disabled={cloudSync.retrying}
        onclick={() => void cloudSync.retryPending(false, toast.gameId)}
      >
        {t("重试")}
      </button>
    {:else if toast.kind === "conflict"}
      <button
        type="button"
        class="quiet sync-toast-act"
        onclick={() => {
          const id = toast.gameId;
          cloudSync.dismissToast();
          nav.go({ name: "game-saves", gameId: id });
        }}
      >
        {t("处理")}
      </button>
    {/if}
    {#if toast.kind === "failed" || toast.kind === "conflict"}
      <button
        type="button"
        class="sync-toast-close"
        aria-label={t("关闭")}
        onclick={() => cloudSync.dismissToast()}
      >
        <Icon name="close" size={14} stroke={1.6} />
      </button>
    {/if}
  </div>
{/if}

{#key locale()}
<FolderChoice />
<ComponentPrompt />
<SelectSheet />
<GamepadHintBar />
{#if route.name === "game"}
  <Game gameId={route.gameId} gameView={device.gameView} phone={device.touch} />
{:else}
  <!-- One tree for every layout: the sidebar comes and goes around the page,
       so a page both layouts share stays mounted when the window resizes.
       Phone pages in a wide window keep a centered column; launch is already
       centered over its full-bleed backdrop. -->
  <div class="shell" class:phone={!sidebar}>
    {#if sidebar}<Sidebar />{/if}
    <div
      class="content"
      class:page={sidebar}
      class:column={phonePage && !device.phone && route.name !== "launch"}
      class:inset={device.touch && !phonePage && !gallery}
    >
      {#if !phonePage}<JitBanner />{/if}
      {#if !phonePage && route.name === "library"}<UpdateNotice /><UnsentNotice /><AndroidStorageBanner />{/if}
      {#if route.name === "library"}
        {@const view = untrack(() => new LibraryView())}
        {#if gallery}
          <GalleryLibrary {view} filter={route.filter} />
        {:else if phonePage}
          <PhoneLibrary {view} filter={route.filter} />
        {:else}
          <Library {view} filter={route.filter} />
        {/if}
      {:else if route.name === "install"}
        {#key route.gameId}
          {#if phonePage}<PhoneInstall gameId={route.gameId} />{:else}<Install gameId={route.gameId} />{/if}
        {/key}
      {:else if route.name === "stats"}
        <Stats />
      {:else if route.name === "import"}
        {#if phonePage}<PhoneImport />{:else}<Import />{/if}
      {:else if route.name === "scan"}
        {#if phonePage}<PhoneScan />{:else}<Scan />{/if}
      {:else if route.name === "network"}
        <Network />
      {:else if route.name === "play-accounts"}
        <PlayAccounts />
      {:else if route.name === "game-review"}
        {#key route.gameId}<GameReview gameId={route.gameId} />{/key}
      {:else if route.name === "settings"}
        <Settings />
      {:else if route.name === "about"}
        <About />
      {:else if route.name === "advanced"}
        <Advanced />
      {:else if (route.name === "game-advanced" || route.name === "game-files") && !library.get(route.gameId)}
        <Subpage title={t(route.name === "game-advanced" ? "高级设置" : "游戏文件")}>
          <p role="status">{t(library.loading ? "加载中" : "找不到这个游戏")}</p>
          {#if !library.loading}
            <button class="secondary" onclick={() => nav.home()}>{t("返回游戏库")}</button>
          {/if}
        </Subpage>
      {:else if route.name === "game-advanced"}
        {#key route.gameId}<Advanced gameId={route.gameId} />{/key}
      {:else if route.name === "diagnostics"}
        <Diagnostics />
      {:else if route.name === "reports"}
        <Reports />
      {:else if route.name === "covers"}
        <Subpage title={t("封面刮削")}><CoverManager /></Subpage>
      {:else if route.name === "cards"}
        <Subpage title={t("卡片与角标")} grouped><SettingsCards /></Subpage>
      {:else if route.name === "appearance"}
        <Subpage title={t("外观")}><SettingsAppearance phone={device.phone} /></Subpage>
      {:else if route.name === "gamepad"}
        <Gamepad />
      {:else if route.name === "radial"}
        <QuickControls />
      {:else if route.name === "subtitles"}
        <SubtitleSettings />
      {:else if route.name === "game-storage" || route.name === "game-files"}
        <GameStorage gameId={route.name === "game-files" ? route.gameId : undefined} />
      {:else if route.name === "screenshot-storage"}
        <ScreenshotStorage />
      {:else if route.name === "save-storage"}
        <SaveStorage />
      {:else if route.name === "save-sync"}
        <SaveSync />
      {:else if route.name === "game-saves"}
        <GameSaves gameId={route.gameId} />
      {:else if route.name === "wine-env"}
        <WineEnvironment />
      {:else if route.name === "game-run"}
        <GameRun gameId={route.gameId} />
      {:else if route.name === "game-settings"}
        {#if phonePage}<PhoneGameSettings gameId={route.gameId} />{:else}<GameSettings gameId={route.gameId} />{/if}
      {:else if route.name === "launch"}
        {#if phonePage}<PhoneLaunch gameId={route.gameId} skipSync={route.skipSync ?? false} exe={route.exe} />{:else}<Launch gameId={route.gameId} skipSync={route.skipSync ?? false} exe={route.exe} />{/if}
      {:else if route.name === "recovery"}
        <Recovery gameId={route.gameId} problem={route.problem} />
      {:else if route.name === "report"}
        {#if phonePage}
          <PhoneReport gameId={route.gameId} crash={route.crash} problem={route.problem} />
        {:else}
          <Report gameId={route.gameId} crash={route.crash} problem={route.problem} />
        {/if}
      {/if}
    </div>
  </div>
{/if}

{/key}

<style>
  .error-notice {
    position: fixed;
    z-index: 100;
    top: calc(var(--safe-top) + 16px);
    left: 50%;
    transform: translateX(-50%);
    width: min(520px, calc(100vw - 32px));
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 10px 10px 14px;
    border-radius: 12px;
    background: var(--pop);
    color: var(--fg);
    border: 1px solid var(--line);
    box-shadow: 0 14px 36px rgba(0, 0, 0, 0.2), 0 2px 6px rgba(0, 0, 0, 0.06);
    font-size: 13px;
    line-height: 1.45;
  }
  .error-icon {
    flex: 0 0 auto;
    display: grid;
    color: var(--danger);
  }
  .error-msg {
    flex: 1;
    min-width: 0;
  }
  .error-notice .quiet {
    flex: 0 0 auto;
    min-height: var(--action-height);
    box-sizing: border-box;
    padding: 0 var(--action-padding);
    border-radius: var(--radius-pill);
    display: inline-flex;
    align-items: center;
  }
  .sync-toast {
    position: fixed;
    z-index: 95;
    bottom: calc(var(--safe-bottom) + 18px);
    left: 50%;
    transform: translateX(-50%);
    max-width: min(460px, calc(100vw - 32px));
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px 8px 14px;
    border-radius: 99px;
    background: var(--pop);
    color: var(--fg);
    border: 1px solid var(--line);
    box-shadow: 0 12px 30px rgba(0, 0, 0, 0.18), 0 2px 6px rgba(0, 0, 0, 0.06);
    font-size: 13px;
    line-height: 1.35;
  }
  .save-hint {
    pointer-events: none;
    bottom: calc(var(--safe-bottom) + var(--control-height));
    max-width: min(28rem, calc(100vw - 2 * max(var(--safe-left), var(--safe-right), var(--control-padding))));
    padding: var(--label-gap) var(--control-padding);
    gap: var(--inline-gap);
    font-size: var(--text-caption);
  }
  .sync-toast-dot {
    flex: 0 0 auto;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--fg3);
  }
  .sync-toast-dot.uploading {
    background: var(--accent);
    animation: sync-pulse 1.1s ease-in-out infinite;
  }
  .sync-toast-dot.ok {
    background: var(--ok);
  }
  .sync-toast-dot.warn {
    background: var(--warn);
  }
  .sync-toast-dot.danger {
    background: var(--danger);
  }
  @keyframes sync-pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.35; }
  }
  .sync-toast-msg {
    flex: 1 1 auto;
    min-width: 0;
  }
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .sync-toast-act {
    flex: 0 0 auto;
    height: 28px;
    padding: 0 11px;
    border-radius: 14px;
    font-size: 12.5px;
    display: inline-flex;
    align-items: center;
  }
  .sync-toast-close {
    all: unset;
    flex: 0 0 auto;
    width: 26px;
    height: 26px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    color: var(--fg3);
    cursor: pointer;
  }
  .sync-toast-close:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .sync-toast-close:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .shell {
    position: relative;
    height: 100%;
    display: flex;
    background: var(--canvas, var(--bg));
    color: var(--fg);
    overflow: hidden;
  }
  .shell.phone {
    flex-direction: column;
  }
  .content {
    flex: 1 1 0;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .page {
    view-transition-name: page;
  }
  /* A persistent named layer can prevent Chromium from blurring the covers
     behind floating controls. Keep it only while capturing and animating. */
  :global(:root[data-layout="floating"]:not(:active-view-transition)) .page {
    view-transition-name: none;
  }
  .column {
    align-items: center;
  }
  .column > :global(*) {
    width: 100%;
    max-width: 720px;
  }
  /* Desktop pages on a tablet or an unfolded phone: the status bar and home
     indicator. */
  .inset {
    padding: var(--safe-top) var(--safe-right) var(--safe-bottom) 0;
  }
</style>
