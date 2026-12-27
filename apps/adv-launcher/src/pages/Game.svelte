<script lang="ts">
  import { motionMs } from "../lib/reduced-motion";
  import { t } from "../lib/i18n.svelte";
  import { onMount, untrack } from "svelte";
  import SubtitleHud from "../components/SubtitleHud.svelte";
  import UpscalingSelect from "../components/UpscalingSelect.svelte";
  import SettingsDisclosure from "../components/SettingsDisclosure.svelte";
  import DisplaySelect from "../components/DisplaySelect.svelte";
  import { appearance, displayEffects, prefs, savePrefs, type DisplayEffects, type FastForward } from "../lib/prefs.svelte";
  import { filterOverride, gameFilter, pictureSummary, setGameFilter } from "../lib/upscaling.svelte";
  import { playback } from "../lib/playback";
  import { clampVolume } from "../lib/game-audio";
  import { loadGameSetup, saveGameSetup } from "../lib/fake-settings";
  import Icon from "../components/Icon.svelte";
  import { call, onHostEvent, preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { libraryInspectDisc } from "../lib/host";
  import { pauser, runs } from "../lib/launch.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { network, networkError } from "../lib/network.svelte";
  import { canReveal, reveal, revealLabel } from "../lib/reveal";
  import { modal, onOverlayInput, region, shown, type Rect } from "../lib/overlay";
  import { screen, trackScreen, type GameLayout } from "../lib/screen.svelte";
  import { drawerEdgeInset, preferredDrawerSide, type DrawerSide } from "../lib/touch-layout";
  import { tap } from "../lib/tap";
  import CustomKeys from "../components/CustomKeys.svelte";
  import FrameEditor from "../components/FrameEditor.svelte";
  import GamepadPanel from "../components/GamepadPanel.svelte";
  import TouchControls from "../components/TouchControls.svelte";
  import QuickRadial from "../components/QuickRadial.svelte";
  import RadialEditor from "../components/RadialEditor.svelte";
  import {
    clampAspect,
    clampZoom,
    contentArea,
    customRect,
    formatAspect,
    formatZoom,
    rectToCustom,
  } from "../lib/custom-frame";
  import { gamepad } from "../lib/gamepad.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { segGlide } from "../lib/seg-glide";
  import GuestDialogs, { type GuestDialogSet } from "../components/GuestDialogs.svelte";
  import GuestMenuSheet, { type GuestMenu } from "../components/GuestMenu.svelte";
  import {
    gameKeyProfile,
    gameKeyProfileId,
    keyProfiles,
    setGameKeyProfile,
  } from "../lib/key-layouts.svelte";
  import { textLang } from "../lib/text-lang";

  /**
   * The in-game overlay. The native game view is under this transparent page;
   * only elements attached with `region` or `modal` take input from it, every
   * other press reaches the game (see lib/overlay.ts).
   *
   * The pause menu opens from the pause button (desktop; in the title bar on
   * macOS), the edge grip and the back gesture (phone), and ⌘. in the macOS
   * menu. Esc is never taken
   * from the game: many games use it themselves, so it only closes this
   * overlay's own layers while they hold the keyboard.
   */
  let { gameId, gameView, phone }: { gameId: string; gameView: boolean; phone: boolean } = $props();

  const game = $derived(library.get(gameId));

  type View = "closed" | "menu" | "gamepad" | "radial" | "subtitles" | "confirm";
  let subtitleParent = $state<"closed" | "menu">("closed");
  let subtitles: SubtitleHud;
  let view = $state<View>(untrack(() => runs.takePauseAfterReport(gameId)) ? "menu" : "closed");
  let gamepadPicking = $state(false);
  let radialPicking = $state(false);
  let editingKeys = $state(false);
  let editingFrame = $state(false);
  const touchHidden = $derived(
    prefs.hideControls || (gamepad.hasConnected && gamepad.config.autoHideTouch),
  );
  const activeProfileId = $derived(phone ? gameKeyProfileId(gameId) : null);
  const activeProfile = $derived(phone ? gameKeyProfile(gameId) : null);
  const customWithoutMenu = $derived(
    activeProfile !== null &&
      !activeProfile.items.some(
        (it) => it.type === "key" && it.binding.kind === "sys" && it.binding.sys === "menu",
      ),
  );
  /** The menu was opened by the back gesture; shows the edge hint briefly. */
  let backHint = $state<DrawerSide | null>(null);
  let pendingRecallHint = $state(false);
  let recallHint = $state(false);
  let textBar = $state(false);
  let text = $state("");
  let textInput = $state<HTMLInputElement | null>(null);
  let backspacePointer: number | null = null;
  let backspaceFromPointer = false;
  let backspaceReleaseTimer: ReturnType<typeof setTimeout> | undefined;
  let backspaceHoldTimer: ReturnType<typeof setTimeout> | undefined;
  let backspaceRepeatTimer: ReturnType<typeof setInterval> | undefined;

  type Scale = "int" | "fit" | "stretch" | "custom";
  let scale = $state<Scale>(untrack(() => playback(gameId).scale));
  let customAspect = $state<number>(untrack(() => playback(gameId).customAspect));
  let customZoom = $state<number>(untrack(() => playback(gameId).customZoom));
  let naturalAspect = $state<number | null>(null);
  let ff = $state<FastForward>(untrack(() => playback(gameId).toggle ? "toggle" : "hold"));
  let effects = $state<Partial<DisplayEffects>>(untrack(() => loadGameSetup(gameId, game?.codepage ?? 932).overrides));
  function pickEffect<K extends keyof DisplayEffects>(key: K, value: DisplayEffects[K] | "inherit") {
    const setup = loadGameSetup(gameId, game?.codepage ?? 932);
    if (value === "inherit") delete setup.overrides[key];
    else setup.overrides[key] = value;
    effects = setup.overrides;
    saveGameSetup(gameId, setup);
  }
  let filterError = $state("");
  $effect(() => {
    const filter = gameFilter(gameId);
    if (!gameView) return;
    void call("set_game_filter", { filter }, null)
      .then(() => { filterError = ""; })
      .catch((error) => { filterError = String(error); });
  });
  let volume = $state(untrack(() => playback(gameId).volume));
  let muted = $state(untrack(() => playback(gameId).muted));
  function setVolume(nextVolume: number, nextMuted: boolean) {
    const clamped = clampVolume(nextVolume);
    volume = clamped;
    muted = nextMuted;
    const setup = loadGameSetup(gameId, game?.codepage ?? 932);
    setup.volume = clamped;
    setup.muted = nextMuted;
    saveGameSetup(gameId, setup);
  }
  const floating = $derived(appearance.cardMenu);
  const floatingMenu = $derived(!phone && floating);
  let fps = $derived(prefs.showFps);
  let measuredFps = $state(0);
  type DamageRatios = [number | null, number | null];
  let damageRatios = $state<DamageRatios | null>(null);
  function ratio(value: number | null): string {
    if (value === null) return "–";
    const percent = value * 100;
    return `${Number(percent.toFixed(percent < 10 ? 1 : 0))}%`;
  }
  $effect(() => {
    if (!gameView) return;
    const value = {
      ...playback(gameId, undefined, effects),
      scale,
      customAspect,
      customZoom,
      volume,
      muted,
      toggle: ff === "toggle",
    };
    void call("set_game_playback", { playback: value }, null).catch((e) => filterError = String(e));
  });
  let touchMode = $derived(prefs.touchMode);
  $effect(() => {
    if (!gameView || !phone) return;
    void call("set_touch_mode", { mode: touchMode }, null).catch((e) => filterError = String(e));
  });
  /**
   * Phone: until the game shows its first frame the overlay stays out of the
   * way and a spinner stands over the black screen. A way out appears if
   * loading drags on.
   */
  let presented = $state(false);
  let slowLoad = $state(false);
  $effect(() => {
    if (!gameView || !phone || presented) return;
    const timer = setInterval(() => {
      void call<boolean>("game_presented", {}, true).then((v) => (presented = v));
    }, 150);
    const slow = setTimeout(() => (slowLoad = true), 4_000);
    return () => {
      clearInterval(timer);
      clearTimeout(slow);
    };
  });
  const loading = $derived(phone && gameView && !presented);

  /**
   * Mobile: the game's dialogs and menus, which the overlay draws in place
   * of a native projection. A dialog can come before the first frame.
   */
  let dialogSet = $state<GuestDialogSet>({ active: 0, blocksGame: false, dialogs: [] });
  let guestMenu = $state<GuestMenu | null>(null);
  /** The menu bar opens from the pause menu; a popup opens by itself. */
  let menuOpen = $state(false);

  /** Milliseconds between the presents of the last second, for the phone HUD. */
  let frames = $state<number[]>([]);
  let hudMini = $state(false);
  let hudHeight = $state(0);
  $effect(() => {
    if (!gameView || !fps) return;
    const hud = phone;
    const timer = setInterval(() => {
      if (hud) void call<number[]>("game_frames", {}, []).then((v) => (frames = v));
      else void call<number>("game_fps", {}, 0).then((v) => (measuredFps = v));
    }, hud ? 250 : 500);
    return () => clearInterval(timer);
  });
  const frameStats = $derived.by(() => {
    if (frames.length === 0) return { fps: 0, avg: 0, p99: 0 };
    const avg = frames.reduce((a, b) => a + b, 0) / frames.length;
    const sorted = [...frames].sort((a, b) => a - b);
    const p99 = sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * 0.99))] ?? avg;
    return { fps: 1000 / avg, avg, p99 };
  });
  /** The graph's top in milliseconds: two 60 Hz frames, or more when frames run long. */
  const graphTop = $derived(Math.min(100, Math.max(33.4, ...frames.map((v) => v * 1.15))));
  const graphY = (ms: number) => (30 - (Math.min(ms, graphTop) / graphTop) * 28).toFixed(1);
  const sparkline = $derived(
    frames.map((v, i) => `${((i * 148) / Math.max(1, frames.length - 1)).toFixed(1)},${graphY(v)}`).join(" "),
  );
  function updateOverrides(patch: {
    scale?: Scale;
    customAspect?: number;
    customZoom?: number;
    ff?: FastForward;
  }) {
    const setup = loadGameSetup(gameId, game?.codepage ?? 932);
    Object.assign(setup.overrides, patch);
    saveGameSetup(gameId, setup);
  }

  // The game's disc images: drive D: holds the first until the player puts in
  // another, as setups on several discs ask (WINE-SES-13).
  const installing = $derived(Boolean(game?.setup));
  // svelte-ignore state_referenced_locally
  let discs = $state<string[]>([...loadGameSetup(gameId, game?.codepage ?? 932).discs]);
  let inDrive = $state(untrack(() => discs[0] ?? ""));
  let discBusy = $state(false);
  let discError = $state("");
  let discBarDismissed = $state(false);
  const showQuickDiscBar = $derived(
    view === "closed" &&
      !editingKeys &&
      !editingFrame &&
      !textBar &&
      installing &&
      !discBarDismissed &&
      discs.length > 0,
  );
  function discName(path: string): string {
    return path.split(/[\\/]/).pop() || path;
  }
  async function insertDisc(path: string) {
    if (!path || discBusy || path === inDrive) return;
    discBusy = true;
    discError = "";
    try {
      await call("change_disc", { letter: "D", path }, null);
      inDrive = path;
    } catch (error) {
      discError = String(error);
    } finally {
      discBusy = false;
    }
  }
  async function addAndInsertDisc() {
    if (discBusy) return;
    discBusy = true;
    discError = "";
    try {
      const path = await call<string | null>("pick_game_file", { kind: "disc" }, null);
      if (!path) return;
      if (!discs.includes(path)) {
        const found = await libraryInspectDisc(path);
        if (!found) {
          discError = t("无法读取光盘镜像");
          return;
        }
        discs = [...discs, path];
        const setup = loadGameSetup(gameId, game?.codepage ?? 932);
        saveGameSetup(gameId, { ...setup, discs: [...discs] });
      }
      if (path !== inDrive) {
        await call("change_disc", { letter: "D", path }, null);
        inDrive = path;
      }
    } catch (error) {
      discError = String(error);
    } finally {
      discBusy = false;
    }
  }

  function seedCustomFromCurrent(): { aspect: number; zoom: number } {
    const setup = loadGameSetup(gameId, game?.codepage ?? 932);
    if (setup.overrides.customAspect !== undefined || setup.overrides.customZoom !== undefined) {
      return { aspect: customAspect, zoom: customZoom };
    }
    if (effectiveLayout && effectiveLayout.game.width > 0 && effectiveLayout.game.height > 0) {
      const area = contentArea(effectiveLayout);
      return rectToCustom(area, effectiveLayout.game.width, effectiveLayout.game.height);
    }
    return { aspect: customAspect, zoom: customZoom };
  }

  function pickScale(value: Scale) {
    if (value === "custom" && scale !== "custom") {
      const seeded = seedCustomFromCurrent();
      customAspect = seeded.aspect;
      customZoom = seeded.zoom;
      scale = value;
      updateOverrides({ scale: value, customAspect: seeded.aspect, customZoom: seeded.zoom });
      return;
    }
    scale = value;
    updateOverrides({ scale: value });
  }

  function updateCustomFrame(aspect: number, zoom: number) {
    const nextAspect = clampAspect(aspect);
    const nextZoom = clampZoom(zoom);
    customAspect = nextAspect;
    customZoom = nextZoom;
    if (scale !== "custom") scale = "custom";
    updateOverrides({ scale: "custom", customAspect: nextAspect, customZoom: nextZoom });
  }

  function pickFf(value: FastForward) {
    ff = value;
    updateOverrides({ ff: value });
  }

  let vw = $state(typeof window !== "undefined" ? window.innerWidth : 844);
  let vh = $state(typeof window !== "undefined" ? window.innerHeight : 390);
  const camera = import.meta.env.DEV && preview ? new URLSearchParams(location.search).get("cutout") : null;
  const previewLayout = $derived.by((): GameLayout | null => {
    if (gameView || !phone) return null;
    const cutouts = [];
    if (camera !== null) {
      const hole = camera === "hole";
      const depth = hole ? 26 : 36;
      const span = hole ? 26 : 132;
      const offset = hole ? 10 : 0;
      cutouts.push(vw >= vh
        ? { x: vw - depth - offset, y: (vh - span) / 2, width: depth, height: span }
        : { x: (vw - span) / 2, y: offset, width: span, height: depth });
    }
    const base = {
      width: vw,
      height: vh,
      cutouts,
      cornerRadius: 20,
      gestures: { top: 0, right: 0, bottom: 21, left: 0 },
    };
    const area = contentArea(base);
    if (scale === "stretch") return { ...base, game: area };
    if (scale === "custom") return { ...base, game: customRect(area, customAspect, customZoom) };
    const gw = Math.min(area.width, Math.round((area.height * 4) / 3));
    const gh = Math.min(area.height, Math.round((gw * 3) / 4));
    return {
      ...base,
      game: { x: Math.round((vw - gw) / 2), y: Math.round((vh - gh) / 2), width: gw, height: gh },
    };
  });
  const effectiveLayout = $derived(screen.layout ?? previewLayout);
  const preferredSide = $derived(preferredDrawerSide(effectiveLayout));
  let drawerSide = $state<DrawerSide>("right");
  const drawerInset = $derived(drawerEdgeInset(effectiveLayout, drawerSide));
  const gripInset = $derived(drawerEdgeInset(effectiveLayout, preferredSide));
  $effect(() => {
    if (
      (scale === "fit" || scale === "int") &&
      effectiveLayout &&
      effectiveLayout.game.width > 0 &&
      effectiveLayout.game.height > 0
    ) {
      naturalAspect = clampAspect((effectiveLayout.game.width / effectiveLayout.game.height) * 1000);
    }
  });

  const started = Date.now();
  let now = $state(Date.now());
  onMount(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });
  const sessionMinutes = $derived(Math.max(0, Math.floor((now - started) / 60_000)));

  const fastForwards: { value: FastForward; label: string }[] = [
    { value: "hold", label: t("按住") },
    { value: "toggle", label: t("切换") },
  ];

  const scales = $derived<{ value: Scale; label: string }[]>(
    phone
      ? [
          { value: "int", label: t("整数倍") },
          { value: "fit", label: t("适应") },
          { value: "stretch", label: t("拉伸") },
          { value: "custom", label: t("自定义") },
        ]
      : [
          { value: "int", label: t("整数倍") },
          { value: "fit", label: t("适应") },
          { value: "stretch", label: t("拉伸") },
        ],
  );

  // Diagnostic outline of the published regions: open the game screen with ?regions.
  const showRegions = new URLSearchParams(location.search).has("regions");
  let outlines = $state<Rect[]>([]);
  let outlineModal = $state(false);
  onMount(() =>
    showRegions
      ? onOverlayInput((input) => {
          outlines = input.regions;
          outlineModal = input.modal;
        })
      : undefined,
  );

  // A low controller charge shows on the menu's controller entry. Asked
  // each time the menu opens: no platform reports charge changes.
  $effect(() => {
    if (view === "menu") void gamepad.checkBattery();
  });

  /** The menu comes and goes in one piece; its panel slides or shrinks by `--away`. */
  function pauseLayer(_node: Element) {
    return { duration: motionMs("base"), css: (t: number, u: number) => `opacity: ${t}; --away: ${u}` };
  }

  /** The menu moved on to another of its panels, which then has an entrance of its own. */
  let switched = $state(false);
  let lastView: View = "closed";
  $effect.pre(() => {
    if (view === lastView) return;
    switched = view !== "closed" && lastView !== "closed";
    lastView = view;
  });

  function openMenu(side?: DrawerSide) {
    drawerSide = side ?? preferredSide;
    textBar = false;
    editingKeys = false;
    editingFrame = false;
    view = "menu";
  }

  function openSubtitles() {
    subtitleParent = view === "menu" ? "menu" : "closed";
    view = "subtitles";
  }

  function openKeyEditor() {
    if (!activeProfileId) {
      setGameKeyProfile(gameId, keyProfiles()[0]?.id ?? "rpg");
    }
    if (prefs.hideControls) {
      prefs.hideControls = false;
      savePrefs();
    }
    textBar = false;
    editingFrame = false;
    view = "closed";
    editingKeys = true;
  }

  function openFrameEditor() {
    if (scale !== "custom") pickScale("custom");
    textBar = false;
    editingKeys = false;
    view = "closed";
    editingFrame = true;
  }

  function dismissLayer(): boolean {
    if (textBar) textBar = false;
    else if (editingKeys) editingKeys = false;
    else if (editingFrame) editingFrame = false;
    else if (forceAsk) forceAsk = false;
    else if (subtitles.dismissLookup()) return true;
    else if (view === "subtitles") {
      if (subtitles.finishEditing()) view = subtitleParent;
    }
    else if (view === "confirm") view = "menu";
    else if (view === "gamepad" || view === "radial") view = "menu";
    else if (view === "menu") view = "closed";
    else return false;
    return true;
  }

  /** ⌘. and Back step through the launcher overlay before opening it. */
  function togglePause(fromBack: boolean, edge?: DrawerSide) {
    if (dismissLayer()) return;
    openMenu(edge);
    backHint = fromBack ? (edge ?? drawerSide) : null;
  }

  function toggleHideControls() {
    prefs.hideControls = !prefs.hideControls;
    savePrefs();
  }

  /** Where the last screenshot went, or why it failed; `key` restarts the fade. */
  let shotNotice = $state<{ text: string; key: number } | null>(null);
  let shotSeq = 0;
  let shooting = false;
  /** Saves the game's frame, without the overlay, in its screenshot folder (Game files). */
  async function takeScreenshot() {
    if (shooting) return;
    shooting = true;
    let text: string;
    try {
      await call("game_screenshot", { gameId, title: game?.title ?? "" }, null);
      text = t("截图已保存");
      void call("haptic_tick", {}, null).catch(() => {});
    } catch (error) {
      text = `${t("截图失败")}: ${String(error)}`;
    } finally {
      shooting = false;
    }
    shotNotice = { text, key: ++shotSeq };
  }

  $effect(() => {
    const notice = shotNotice;
    if (!notice) return;
    const timer = setTimeout(() => {
      if (shotNotice === notice) shotNotice = null;
    }, 2400);
    return () => clearTimeout(timer);
  });

  function openReport() {
    runs.pauseAfterReport = gameId;
    nav.go({ name: "report", gameId });
  }

  $effect(() => {
    if (!backHint) return;
    const timer = setTimeout(() => (backHint = null), 900);
    return () => clearTimeout(timer);
  });

  $effect(() => {
    if (view === "closed") drawerSide = preferredSide;
  });

  $effect(() => {
    if (view === "gamepad" && !gamepad.showInPauseMenu) {
      view = "menu";
    }
  });

  $effect(() => {
    if (
      !phone ||
      (!prefs.hideControls && !customWithoutMenu) ||
      view !== "closed" ||
      editingKeys ||
      editingFrame ||
      loading ||
      dialogSet.dialogs.length ||
      textBar ||
      stopping
    ) {
      recallHint = false;
      return;
    }
    if (pendingRecallHint || !prefs.hideControlsHintSeen) {
      pendingRecallHint = false;
      if (!prefs.hideControlsHintSeen) {
        prefs.hideControlsHintSeen = true;
        savePrefs();
      }
      recallHint = true;
    }
  });

  $effect(() => {
    if (!recallHint) return;
    // Two lines take longer to read than one.
    const timer = setTimeout(() => (recallHint = false), 3600);
    return () => clearTimeout(timer);
  });

  /** macOS: the window's title bar holds the pause button (see chrome.rs). */
  const titleBar = $derived(gameView && !phone);

  onMount(() => {
    if (titleBar) {
      void call("set_pause_available", { available: true }, null).catch(() => {});
      const title = untrack(() => game?.title) ?? null;
      void call("set_title_bar", { title }, null).catch(() => {});
    }
    const stopPause = onHostEvent("pause", () => togglePause(false));
    const stopGamepadSys = onHostEvent<string>("gamepad_sys", (action) => {
      if (action === "menu") {
        const opening = view === "closed" && !textBar && !editingKeys && !editingFrame && !forceAsk;
        togglePause(false);
        if (opening) spatialNav.enterPadMode();
      } else if (action === "kbd") openTextBar();
      else if (action === "hide") toggleHideControls();
      else if (action === "shot") void takeScreenshot();
    });
    // Losing the last controller mid-play pauses, unless something is open.
    const stopGamepadLost = onHostEvent("gamepad_lost", () => {
      if (view === "closed" && !textBar && !editingKeys && !editingFrame) openMenu();
    });
    // A three-finger tap on the game asks for the keyboard.
    const stopKeyboard = onHostEvent("game_keyboard", () => openTextBar());
    const stopDialogs = onHostEvent<GuestDialogSet>("game_dialogs", (value) => (dialogSet = value));
    const stopMenu = onHostEvent<GuestMenu | null>("game_menu", (value) => {
      guestMenu = value;
      if (!value) menuOpen = false;
    });
    const stopDamage = onHostEvent<[string, DamageRatios | null]>(
      "game_damage_ratios",
      ([id, ratios]) => { if (id === gameId) damageRatios = ratios; },
    );
    const stopScreen = trackScreen();
    const stopBack = nav.onBack((edge) => {
      togglePause(true, edge);
      return true;
    });
    return () => {
      stopBackspace(true);
      if (titleBar) {
        void call("set_pause_available", { available: false }, null).catch(() => {});
        void call("set_title_bar", { title: null }, null).catch(() => {});
      }
      stopPause();
      stopGamepadSys();
      stopGamepadLost();
      stopKeyboard();
      stopDialogs();
      stopMenu();
      stopDamage();
      stopScreen();
      stopBack();
    };
  });

  function sendBackspaceEdge(down: boolean) {
    void call("game_key", { key: 0x08, down }, null).catch(() => {});
  }

  function tapBackspace() {
    if (backspaceReleaseTimer !== undefined) {
      clearTimeout(backspaceReleaseTimer);
      sendBackspaceEdge(false);
    }
    sendBackspaceEdge(true);
    backspaceReleaseTimer = setTimeout(() => {
      backspaceReleaseTimer = undefined;
      sendBackspaceEdge(false);
    }, 60);
  }

  function stopBackspace(releaseNow = false) {
    backspacePointer = null;
    if (backspaceHoldTimer !== undefined) {
      clearTimeout(backspaceHoldTimer);
      backspaceHoldTimer = undefined;
    }
    if (backspaceRepeatTimer !== undefined) {
      clearInterval(backspaceRepeatTimer);
      backspaceRepeatTimer = undefined;
    }
    if (releaseNow && backspaceReleaseTimer !== undefined) {
      clearTimeout(backspaceReleaseTimer);
      backspaceReleaseTimer = undefined;
      sendBackspaceEdge(false);
    }
  }

  function startBackspace(event: PointerEvent) {
    event.preventDefault();
    backspaceFromPointer = true;
    stopBackspace();
    backspacePointer = event.pointerId;
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    tapBackspace();
    backspaceHoldTimer = setTimeout(() => {
      backspaceHoldTimer = undefined;
      backspaceRepeatTimer = setInterval(tapBackspace, 85);
    }, 420);
  }

  $effect(() => {
    if (!textBar) stopBackspace(true);
  });

  function openTextBar() {
    if (view === "subtitles" && !subtitles.finishEditing()) return;
    view = "closed";
    editingKeys = false;
    editingFrame = false;
    textBar = true;
    queueMicrotask(() => textInput?.focus());
  }

  async function send() {
    const value = text;
    if (!value) return;
    text = "";
    textBar = false;
    // Delivered to the guest as IME characters (Runtime::post_text).
    try {
      await call("post_text", { text: value }, value.length);
    } catch (error) {
      console.error("post_text failed", error);
    }
  }

  /**
   * A quit was requested and the game has not ended. Only the quitting bar's
   * 强制结束 forces it; 返回游戏 or the game's end clears this.
   */
  const stopping = $derived(runs.stopping[gameId] === true);

  /**
   * Asks the game to quit and stays here: game_finished leaves this screen.
   * Without a native game view (a browser preview) there is no game to close.
   */
  function quit() {
    if (gameView) {
      void runs.stop(gameId);
    } else {
      // The mock scene has no game_finished event to restore library focus.
      if (import.meta.env.DEV && preview && game) {
        game.lastPlayed = Date.now();
        library.focus = { afterPlay: gameId };
      }
      nav.home();
    }
  }

  /**
   * Asks the game to quit and steps aside so its own prompt can be answered;
   * the quitting bar stays until the game ends or the player returns to it.
   * The phone's library button comes here with no confirmation of our own;
   * only forcing the game asks first.
   */
  let forceAsk = $state(false);
  $effect(() => {
    if (forceAsk || textBar) return nav.onBack(dismissLayer);
  });
  function leave() {
    view = "closed";
    editingKeys = false;
    editingFrame = false;
    textBar = false;
    forceAsk = false;
    quit();
  }

  // The game is paused while the pause menu, key editor or frame editor is
  // open; once a quit is requested the host resumes it so it can answer.
  $effect(() => {
    if (!gameView || (view === "closed" && !editingKeys && !editingFrame)) return;
    return pauser.hold();
  });

  function onkeydown(event: KeyboardEvent) {
    if (event.key !== "Escape" || event.isComposing) return;
    // The key picker registers its own Back handler above the pause panel.
    const picking = (view === "gamepad" && gamepadPicking) || (view === "radial" && radialPicking);
    if (picking ? nav.requestBack() : dismissLayer()) event.preventDefault();
  }

  function onTextKey(event: KeyboardEvent) {
    if (event.key === "Enter" && !event.isComposing) {
      event.preventDefault();
      void send();
    }
  }
</script>

<svelte:window
  {onkeydown}
  onresize={() => {
    vw = window.innerWidth;
    vh = window.innerHeight;
  }}
/>

<div class="game" class:phone>
  {#if !gameView}
    <!-- Stand-in for the native game view when none is attached (browser, Linux). -->
    {#each previewLayout?.cutouts ?? [] as c}
      <div class="camera" aria-hidden="true" style="left: {c.x}px; top: {c.y}px; width: {c.width}px; height: {c.height}px"></div>
    {/each}
    {@const cg = previewLayout?.game}
    <div
      class="scene {cg ? '' : `f-${scale}`}"
      style={cg ? `width: ${cg.width}px; height: ${cg.height}px` : undefined}
      aria-hidden="true"
    >
      <div class="say">
        <div class="who" lang="ja">{t("葵")}</div>
        <div class="line" lang="ja">「夏休み、まだ半分も残ってるんだよ。……だから、もう少しだけ」</div>
      </div>
    </div>
  {/if}

  {#if loading}
    {@const g = screen.layout?.game}
    <div class="loading over fade" style={g ? `left: ${g.x}px; top: ${g.y}px; width: ${g.width}px; height: ${g.height}px` : "inset: 0"}>
      <div class="spinner" role="progressbar" aria-label={t("加载中")}></div>
      <div class="loading-msg">{t("正在准备游戏…")}</div>
      {#if slowLoad && !stopping}
        <button class="quiet" onclick={leave} {@attach region}>{t("退出游戏")}</button>
      {/if}
    </div>
  {:else if damageRatios}
    <div class="fps mono damage-hud" {@attach shown}>
      {#if fps}<span class="fps-reading">{measuredFps.toFixed(0)} FPS</span>{/if}
      <span class="damage-ratio producer" aria-label={`Damage: ${ratio(damageRatios[0])}`}>{ratio(damageRatios[0])}</span>
      <span class="damage-ratio upscale" aria-label={`Upscale recomputed: ${ratio(damageRatios[1])}`}>{ratio(damageRatios[1])}</span>
    </div>
  {:else if fps && phone && effectiveLayout}
    {@const g = effectiveLayout.game}
    <button class="hud mono fade" style="left: {g.x + 10}px; top: {g.y + 10}px" class:mini={hudMini} bind:clientHeight={hudHeight}
      aria-label={t("性能")} onclick={() => (hudMini = !hudMini)} {@attach region}>
      {#if hudMini}
        {frameStats.fps.toFixed(1)}
      {:else}
        <div class="hud-fps"><span>{frameStats.fps.toFixed(1)}</span><small>fps</small></div>
        <svg width="148" height="30" viewBox="0 0 148 30" aria-hidden="true">
          <line x1="0" y1={graphY(1000 / 60)} x2="148" y2={graphY(1000 / 60)} stroke="rgba(255,255,255,.18)" stroke-dasharray="2 3" />
          <polyline points={sparkline} fill="none" stroke="#8fd3a6" stroke-width="1.3" stroke-linejoin="round" />
        </svg>
        <div class="hud-row"><span>{t("帧时间")}</span><span>{frames.length ? frameStats.avg.toFixed(1) : "–"} ms</span></div>
        <div class="hud-row"><span>p99</span><span>{frames.length ? frameStats.p99.toFixed(1) : "–"} ms</span></div>
      {/if}
    </button>
  {:else if fps}
    <div class="fps mono" {@attach shown}>{measuredFps.toFixed(0)} FPS</div>
  {/if}

  {#if network.waiting && !stopping}
    {@const { trouble, detail } = network.waiting}
    <div class="quitting network surface fade" role="status" {@attach region}>
      <span>{trouble === null ? t("正在从网络读取…")
        : trouble === "offline" ? detail === "network_unreachable" ? t("无法连接服务器，正在重试…") : `${networkError(detail)} ${t("正在重试…")}`
        : networkError(trouble === "changed" ? "network_changed" : "network_storage")}</span>
      <button class="quiet" onclick={leave}>{t("退出游戏")}</button>
    </div>
  {/if}

  {#if gameView && stopping}
    <div class="quitting surface fade" role="status" {@attach region}>
      {#if forceAsk}
        <span>{t("强制结束游戏？")}</span>
        <button class="quiet" onclick={() => (forceAsk = false)}>{t("取消")}</button>
        <button class="danger-btn" onclick={() => void runs.stop(gameId, true)}>{t("强制结束")}</button>
      {:else}
        <span>{t("请在游戏内确认退出")}</span>
        <button class="quiet" onclick={() => runs.keep(gameId)}>{t("返回游戏")}</button>
        <button class="danger-btn" onclick={() => (forceAsk = true)}>{t("强制结束")}</button>
      {/if}
    </div>
  {/if}

  {#if view !== "closed"}
    <div class="scrim" transition:pauseLayer {@attach modal}>
      {#if view === "menu"}
        <div
          class="panel"
          class:floatingMenu
          class:pause={!phone && !floatingMenu}
          class:drawer={phone && floating}
          class:pop={!phone && switched}
          class:slide={phone && switched}
          class:left={phone && drawerSide === "left"}
          style={phone ? `--drawer-inset: ${drawerInset}px` : undefined}
          role="dialog"
          aria-modal="true"
          aria-labelledby="pz-title"
        >
          <div class="head">
            <div class="title">
              <h2 id="pz-title" lang={textLang(game?.title ?? t("游戏"))}>{game?.title ?? t("游戏")}</h2>
              <div class="sub">{t("本次")} {sessionMinutes} {t("分钟")}</div>
            </div>
            {#if !phone && !floatingMenu}
              <button class="primary" data-pad-default onclick={() => (view = "closed")}>{t("继续")}</button>
            {/if}
          </div>

          {#snippet lowBattery()}
            {#if gamepad.lowBattery !== null}
              <span class="low-battery" title={t("手柄电量低")}>{gamepad.lowBattery}%</span>
            {/if}
          {/snippet}

          {#snippet discSection()}
            <div class="disc-section">
              <div class="disc-head">
                <span>{t("光盘 (D:)")}</span>
                {#if inDrive}<span class="end mono disc-current" title={inDrive}>{discName(inDrive)}</span>{/if}
              </div>
              <div class="disc-chips" role="group" aria-label={t("选择光盘")}>
                {#each discs as path, i (path)}
                  <button
                    type="button"
                    class="disc-chip"
                    class:on={path === inDrive}
                    disabled={discBusy}
                    aria-pressed={path === inDrive}
                    title={discName(path)}
                    onclick={() => void insertDisc(path)}
                  >{t("光盘 {0}", i + 1)}</button>
                {/each}
                <button
                  type="button"
                  class="disc-chip add"
                  disabled={discBusy}
                  onclick={() => void addAndInsertDisc()}
                >{t("选择其他光盘…")}</button>
              </div>
              {#if discError}<p class="disc-error" role="alert">{discError}</p>{/if}
            </div>
          {/snippet}

          {#snippet shortcuts()}
            <div class="action-grid">
              {#if guestMenu && !guestMenu.popup}
                <button class="atile" onclick={() => { view = "closed"; menuOpen = true; }}>
                  <Icon name="menu" size={15} />
                  <span>{t("游戏菜单")}</span>
                </button>
              {/if}
              {#if gamepad.showInPauseMenu}
                <button class="atile" aria-label={t("手柄按键")} onclick={() => (view = "gamepad")}>
                  <Icon name="gamepad" size={15} />
                  <span>{t(floating ? "手柄" : "手柄按键")}</span>
                  {@render lowBattery()}
                </button>
              {/if}
              <button class="atile" aria-label={t("快捷轮盘")} onclick={() => (view = "radial")}>
                <Icon name="radial" size={15} />
                <span>{t(floating ? "轮盘" : "快捷轮盘")}</span>
              </button>
              <button class="atile" aria-label={t("字幕与翻译")} onclick={openSubtitles}>
                <Icon name="captions" size={15} />
                <span>{t("字幕")}</span>
              </button>
              <button class="atile" onclick={() => void takeScreenshot()}>
                <Icon name="camera" size={15} />
                <span>{t("截图")}</span>
              </button>
              {#if phone}
                <button class="atile" aria-label={t("调整画面比例")} onclick={openFrameEditor}>
                  <Icon name="frame" size={15} />
                  <span>{t(floating ? "比例" : "调整画面比例")}</span>
                </button>
                <button class="atile" aria-label={t("自定义键位")} onclick={openKeyEditor}>
                  <Icon name="grid" size={15} />
                  <span>{t(floating ? "键位" : "自定义键位")}</span>
                </button>
              {:else if canReveal() && game}
                <button class="atile" disabled={game.offline !== null} onclick={() => game && reveal(game.path)}>
                  <Icon name="folder" size={15} />
                  <span>{t(revealLabel())}</span>
                </button>
              {/if}
              <button class="atile" aria-label={t("输入文字")} onclick={openTextBar}>
                <Icon name="keyboard" size={15} />
                <span>{t(floating ? "输入" : "输入文字")}</span>
              </button>
              <button class="atile" aria-label={t("报告问题")} onclick={openReport}>
                <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 14V2.5M3.5 3h8.2l-1.7 3 1.7 3H3.5"></path></svg>
                <span>{t(floating ? "报告" : "报告问题")}</span>
              </button>
            </div>
          {/snippet}
          {#snippet toggles()}
            <div class="toggle-chips">
              <button
                type="button"
                class="tchip"
                class:on={touchMode === "trackpad"}
                role="switch"
                aria-checked={touchMode === "trackpad"}
                onclick={() => { prefs.touchMode = touchMode === "trackpad" ? "direct" : "trackpad"; savePrefs(); }}
              >{t("触控板模式")}</button>
              <button
                type="button"
                class="tchip"
                class:on={prefs.hideControls}
                role="switch"
                aria-checked={prefs.hideControls}
                onclick={() => {
                  const next = !prefs.hideControls;
                  prefs.hideControls = next;
                  pendingRecallHint = next;
                  savePrefs();
                }}
              >{t("隐藏控件")}</button>
              <button
                type="button"
                class="tchip"
                class:on={fps}
                role="switch"
                aria-checked={fps}
                onclick={() => { prefs.showFps = !fps; savePrefs(); }}
              >{t("帧率显示")}</button>
            </div>
          {/snippet}

          <div class="middle">
            {#if phone && floating}
              {@render shortcuts()}
              {@render toggles()}
            {/if}
            {#if phone && installing && (discs.length > 0 || installing)}
              {@render discSection()}
              <div class="sep"></div>
            {/if}
            <div class="rows">
              <SettingsDisclosure label={t("画面效果")} value={pictureSummary(gameFilter(gameId), effects)}>
                <div class="prow">
                  <span>{t("超分辨率")}</span>
                  <UpscalingSelect value={filterOverride(gameId) ?? "inherit"} inherit={prefs.filter}
                    onpick={(value) => setGameFilter(gameId, value)} />
                </div>
                {#each displayEffects as { key, label, options } (key)}
                  <div class="prow">
                    <span>{t(label)}</span>
                    <DisplaySelect label={t(label)} {options} value={effects[key] ?? "inherit"} inherit={prefs[key]}
                      onpick={(v) => pickEffect(key, v)} />
                  </div>
                {/each}
              </SettingsDisclosure>
              {#if filterError}<p role="alert">{filterError}</p>{/if}
            </div>
            <div class="sep"></div>
          {#if gameView || preview}
            <div class="rows">
              <div class="prow">
                <span>{t("画面")}</span>
                <div class="seg" {@attach segGlide} class:compact={scales.length > 3} role="group" aria-label={t("画面")}>
                  {#each scales as o (o.value)}
                    <button class:on={scale === o.value} aria-pressed={scale === o.value} onclick={() => pickScale(o.value)}>{o.label}</button>
                  {/each}
                </div>
              </div>
              <div class="prow">
                <span>{t("快进键")}</span>
                <div class="seg" {@attach segGlide} role="group" aria-label={t("快进键")}>
                  {#each fastForwards as o (o.value)}
                    <button class:on={ff === o.value} aria-pressed={ff === o.value} onclick={() => pickFf(o.value)}>{o.label}</button>
                  {/each}
                </div>
              </div>
              <div class="prow">
                <span>{t("音量")}</span>
                <div class="vol">
                  <button class="ibtn" class:on={muted} aria-label={t("静音")} aria-pressed={muted} onclick={() => setVolume(volume, !muted)}>
                    <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="M2.5 6h2.2L8 3.2v9.6L4.7 10H2.5z" />
                      {#if muted}<path d="M10.5 6l3.5 4M14 6l-3.5 4" />{:else}<path d="M10.6 5.6a3.4 3.4 0 0 1 0 4.8M12.4 3.9a5.8 5.8 0 0 1 0 8.2" />{/if}
                    </svg>
                  </button>
                  <div class="slider" class:muted>
                    <div class="slider-in">
                      <div class="rail"><div class="rfill" style="width: {volume}%"></div></div>
                      <div class="thumb" style="left: {volume}%"></div>
                    </div>
                    <input type="range" min="0" max="100" step="1" value={volume} oninput={(e) => setVolume(Number(e.currentTarget.value), false)} aria-label={t("音量")} />
                  </div>
                </div>
              </div>
              {#if gamepad.showInPauseMenu}
                <!-- This game's controller preset; the default follows the controller and Settings. -->
                <div class="prow">
                  <span>{t("手柄预设")}</span>
                  <select
                    class="pselect"
                    aria-label={t("手柄预设")}
                    value={gamepad.config.gameProfiles[gameId] ?? ""}
                    onchange={(e) => gamepad.setGameProfile(gameId, e.currentTarget.value || null)}
                  >
                    <option value="">{t("跟随全局")}</option>
                    {#each gamepad.config.profiles as p (p.id)}
                      <option value={p.id}>{p.builtin ? t(p.name) : p.name}</option>
                    {/each}
                  </select>
                </div>
              {/if}
              {#if phone}
                <div class="prow">
                  <span>{t("键位方案")}</span>
                  <select
                    class="pselect"
                    aria-label={t("键位方案")}
                    value={activeProfileId ?? ""}
                    onchange={(e) => {
                      const val = e.currentTarget.value;
                      setGameKeyProfile(gameId, val || null);
                    }}
                  >
                    <option value="">{t("默认")}</option>
                    {#each keyProfiles() as p (p.id)}
                      <option value={p.id}>{p.builtin && p.name === "快捷键" ? t("快捷键") : p.name}</option>
                    {/each}
                  </select>
                </div>
                {#if !floating}{@render toggles()}{/if}
              {:else}
                <div class="prow">
                  <span>{t("帧率显示")}</span>
                  <button class="sw" class:on={fps} role="switch" aria-checked={fps} aria-label={t("帧率显示")} onclick={() => { prefs.showFps = !fps; savePrefs(); }}></button>
                </div>
              {/if}
            </div>
            <div class="sep"></div>
          {/if}
          {#if phone || floatingMenu}
            {#if (phone && !installing && discs.length > 0) || (floatingMenu && (discs.length > 0 || installing))}
              {@render discSection()}
              <div class="sep"></div>
            {/if}
            {#if !phone || !floating}{@render shortcuts()}{/if}
          {:else}
            <div class="group">
              {#if guestMenu && !guestMenu.popup}
                <button class="qrow" onclick={() => { view = "closed"; menuOpen = true; }}>{t("游戏菜单…")}</button>
              {/if}
              {#if discs.length > 0 || installing}
                {@render discSection()}
              {/if}
              {#if gamepad.showInPauseMenu}
                <button class="qrow" onclick={() => (view = "gamepad")}>
                  <span>{t("手柄按键…")}</span>
                  <span class="end">{@render lowBattery()}<Icon name="gamepad" /></span>
                </button>
              {/if}
              <button class="qrow" onclick={() => (view = "radial")}>
                <span>{t("快捷轮盘…")}</span>
                <span class="end"><Icon name="radial" /></span>
              </button>
              <button class="qrow" onclick={openSubtitles}>
                <span>{t("字幕与翻译")}</span>
                <span class="end"><Icon name="captions" /></span>
              </button>
              <button class="qrow" onclick={openTextBar}>
                <span>{t("输入文字…")}</span>
                <span class="end"><Icon name="keyboard" /></span>
              </button>
              <button class="qrow" onclick={() => void takeScreenshot()}>
                <span>{t("截图")}</span>
                <span class="end"><Icon name="camera" /></span>
              </button>
              <button class="qrow" onclick={openReport}>{t("报告问题…")}</button>
              {#if canReveal() && game}
                <button class="qrow" disabled={game.offline !== null} onclick={() => game && reveal(game.path)}>{t(revealLabel())}</button>
              {/if}
            </div>
          {/if}
          </div>
          <div class="sep"></div>
          {#if phone || floatingMenu}
            <div class="foot-bar">
              <button class="foot-exit" onclick={() => (view = "confirm")}><Icon name="exit" />{t("退出游戏")}</button>
              <button class="primary foot-resume" data-pad-default onclick={() => (view = "closed")}>{t("继续")}</button>
            </div>
          {:else}
            <div class="group" style="padding-bottom: 10px">
              <button class="qrow" onclick={() => (view = "confirm")}><Icon name="exit" />{t("退出游戏")}</button>
            </div>
          {/if}
        </div>
      {:else if view === "gamepad"}
        <div
          class="panel gamepad controller"
          class:drawer={phone && floating}
          class:pop={!phone && switched}
          class:slide={phone && switched}
          class:left={phone && drawerSide === "left"}
          style={phone ? `--drawer-inset: ${drawerInset}px` : undefined}
          role="dialog"
          aria-modal="true"
          aria-labelledby="pz-gp-title"
        >
          {#if !(phone && gamepadPicking)}
            <div class="head gp-head">
              <div class="gp-head-left">
                <button type="button" class="quiet gp-back" onclick={() => (view = "menu")}>
                  <Icon name="chevron-left" size={14} />{t("返回")}
                </button>
                <h2 id="pz-gp-title">{t("手柄按键")}</h2>
              </div>
              <button class="primary" onclick={() => (view = "closed")}>{t("继续")}</button>
            </div>
          {/if}
          <div class="middle gp-body" class:gp-picking={phone && gamepadPicking}>
            <GamepadPanel
              {gameId}
              inPause
              compact={phone}
              onpickingchange={(v) => (gamepadPicking = v)}
            />
          </div>
        </div>
      {:else if view === "radial"}
        <div
          class="panel gamepad radial"
          class:drawer={phone && floating}
          class:pop={!phone && switched}
          class:slide={phone && switched}
          class:left={phone && drawerSide === "left"}
          style={phone ? `--drawer-inset: ${drawerInset}px` : undefined}
          role="dialog"
          aria-modal="true"
          aria-labelledby="pz-radial-title"
        >
          {#if !(phone && radialPicking)}
            <div class="head gp-head">
              <div class="gp-head-left">
                {#if !radialPicking}
                  <button type="button" class="quiet gp-back" onclick={() => (view = "menu")}>
                    <Icon name="chevron-left" size={14} />{t("返回")}
                  </button>
                {/if}
                <h2 id="pz-radial-title">{t("快捷轮盘")}</h2>
              </div>
              <button class="primary" onclick={() => (view = "closed")}>{t("继续")}</button>
            </div>
          {/if}
          <div class="middle gp-body" class:gp-picking={radialPicking}>
            <RadialEditor {gameId} onpickingchange={(v) => (radialPicking = v)} />
          </div>
        </div>
      {:else if view === "confirm"}
        <div
          class="panel confirm"
          class:drawer={phone && floating}
          class:pop={!phone && switched}
          class:slide={phone && switched}
          class:left={phone && drawerSide === "left"}
          style={phone ? `--drawer-inset: ${drawerInset}px` : undefined}
          role="alertdialog"
          aria-modal="true"
          aria-labelledby="pz-quit"
          aria-describedby="pz-quit-d"
        >
          <h2 id="pz-quit">{t("退出游戏？")}</h2>
          <p id="pz-quit-d">{t("未在游戏内保存的进度会丢失")}</p>
          {#if phone}
            <div style="flex: 1"></div>
            <div style="display: flex; flex-direction: column; gap: 8px">
              <button class="secondary quit-action" onclick={leave}>{t("退出")}</button>
              <button class="secondary" data-pad-default onclick={() => (view = "menu")}>{t("取消")}</button>
            </div>
          {:else}
            <div style="display: flex; gap: 8px; margin-top: 18px">
              <button class="secondary" data-pad-default style="flex: 1" onclick={() => (view = "menu")}>{t("取消")}</button>
              <button class="secondary quit-action" style="flex: 1" onclick={leave}>{t("退出")}</button>
            </div>
          {/if}
        </div>
      {/if}
    </div>
  {:else if loading || dialogSet.dialogs.length}
    <!-- The controls wait for the game's first frame and step aside for its dialogs. -->
  {:else if phone && editingFrame && effectiveLayout}
    <FrameEditor
      layout={effectiveLayout}
      aspect={customAspect}
      zoom={customZoom}
      {naturalAspect}
      onchange={updateCustomFrame}
      ondone={() => (editingFrame = false)}
    />
  {:else if phone && editingKeys && activeProfile}
    <CustomKeys
      {gameId}
      profile={activeProfile}
      layout={effectiveLayout}
      editing={true}
      latchCtrl={ff === "toggle"}
      onmenu={() => openMenu()}
      onkeyboard={openTextBar}
      ondone={() => (editingKeys = false)}
    />
  {:else if phone && !touchHidden && activeProfile}
    {#if !stopping}
      <CustomKeys
        {gameId}
        profile={activeProfile}
        layout={effectiveLayout}
        editing={false}
        onsubtitle={action => subtitles.shortcut(action)}
        latchCtrl={ff === "toggle"}
        onmenu={() => openMenu()}
        onkeyboard={openTextBar}
        ondone={() => (editingKeys = false)}
      />
    {/if}
  {:else if phone && !touchHidden && effectiveLayout}
    {#if !stopping}
      <TouchControls layout={effectiveLayout} latchCtrl={ff === "toggle"} onlibrary={leave} onmenu={() => openMenu()} onkeyboard={openTextBar} />
    {/if}
  {:else if phone && !prefs.hideControls}
    <button
      class="grip fade"
      class:left={preferredSide === "left"}
      style={`--grip-inset: ${gripInset}px`}
      aria-label={t("暂停菜单")}
      {...tap(() => openMenu())}
      {@attach region}
    ><span></span></button>
  {:else if !phone && !titleBar}
    <button class="float fade" aria-label={t("暂停菜单")} onclick={() => openMenu()} {@attach region}>
      <Icon name="pause" />
    </button>
  {/if}

  <SubtitleHud
    bind:this={subtitles}
    {gameId}
    {game}
    codepage={game?.codepage ?? 932}
    panel={view === "subtitles"}
    playing={view === "closed" && !textBar && !editingKeys && !editingFrame && !dialogSet.dialogs.length && !stopping}
    compact={phone && !touchHidden && prefs.touchControls}
    frame={effectiveLayout?.game}
    inset={fps && phone && effectiveLayout ? hudHeight + 18 : fps || damageRatios ? 44 : 0}
    onopen={openSubtitles}
    onback={subtitleParent === "menu" ? dismissLayer : undefined}
    onresume={() => (view = "closed")}
  />

  {#if gameView}
    <QuickRadial
      {gameId}
      layout={effectiveLayout}
      blocked={view !== "closed" ||
        textBar ||
        editingKeys ||
        editingFrame ||
        loading ||
        stopping ||
        dialogSet.dialogs.length > 0 ||
        Boolean(guestMenu && (menuOpen || guestMenu.popup))}
      paused={view !== "closed"}
      onmenu={() => openMenu()}
      ontogglemenu={() => togglePause(false)}
      onkeyboard={openTextBar}
      onhide={toggleHideControls}
      onscreenshot={() => void takeScreenshot()}
      onsubtitle={action => subtitles.shortcut(action)}
    />
  {/if}

  {#if guestMenu && (menuOpen || guestMenu.popup) && view === "closed"}
    <GuestMenuSheet menu={guestMenu} onclose={(cancelled) => {
      if (cancelled && menuOpen && !guestMenu?.popup) openMenu();
      menuOpen = false;
    }} />
  {/if}

  {#if dialogSet.dialogs.length && view === "closed"}
    <GuestDialogs set={dialogSet} />
  {/if}

  {#if showQuickDiscBar}
    <div class="disc-bar surface fade" role="toolbar" aria-label={t("光盘切换")} {@attach region}>
      <span class="disc-bar-drive mono">D:</span>
      <div class="disc-bar-chips">
        {#each discs as path, i (path)}
          <button
            type="button"
            class="disc-bar-btn"
            class:on={path === inDrive}
            disabled={discBusy}
            aria-pressed={path === inDrive}
            title={discName(path)}
            onclick={() => void insertDisc(path)}
          >{t("盘 {0}", i + 1)}</button>
        {/each}
        <button
          type="button"
          class="disc-bar-btn add"
          disabled={discBusy}
          title={t("选择其他光盘…")}
          aria-label={t("选择其他光盘…")}
          onclick={() => void addAndInsertDisc()}
        ><Icon name="plus" size={13} stroke={1.6} /></button>
      </div>
      {#if inDrive}
        <span class="disc-bar-name mono" title={inDrive}>{discName(inDrive)}</span>
      {/if}
      <button
        type="button"
        class="disc-bar-close"
        aria-label={t("关闭")}
        title={t("关闭")}
        onclick={() => (discBarDismissed = true)}
      ><Icon name="close" size={13} stroke={1.6} /></button>
    </div>
    {#if discError}
      <div class="disc-bar-err surface fade" role="alert" {@attach shown}>{discError}</div>
    {/if}
  {/if}

  {#if recallHint}
    <div class="recall-hint over fade" role="status" aria-live="polite" {@attach shown}>
      <span>{t(device.platform === "android" ? "使用返回手势或返回键可打开菜单" : "从屏幕左或右边缘向内滑可打开菜单")}</span>
      <!-- With the controls gone, the radial is the way to their keys. -->
      <span>{t("双指长按呼出快捷轮盘")}</span>
    </div>
  {/if}

  {#if shotNotice}
    {#key shotNotice.key}
      <div class="shot-notice over fade" role="status" aria-live="polite" {@attach shown}>{shotNotice.text}</div>
    {/key}
  {/if}

  {#if backHint}
    <div class="back" class:right={backHint === "right"} aria-hidden="true" {@attach shown}>
      <Icon name="chevron-left" size={18} stroke={1.8} />
    </div>
  {/if}

  {#if textBar}
    <div class="surface textbar fade" role="dialog" aria-label={t("输入文字")} {@attach region}>
      <span class="kbd"><Icon name="keyboard" /></span>
      <input
        bind:this={textInput}
        bind:value={text}
        onkeydown={onTextKey}
        class="text"
        lang="ja"
        aria-label={t("要发送的文字")}
        autocomplete="off"
        spellcheck="false"
      />
      <button
        type="button"
        class="text-key"
        aria-label={t("退格")}
        title={t("退格")}
        onmousedown={(e) => e.preventDefault()}
        onpointerdown={startBackspace}
        onpointerup={(e) => { if (e.pointerId === backspacePointer) stopBackspace(); }}
        onpointercancel={(e) => { if (e.pointerId === backspacePointer) stopBackspace(); }}
        onlostpointercapture={() => stopBackspace()}
        onclick={() => {
          if (backspaceFromPointer) {
            backspaceFromPointer = false;
            return;
          }
          tapBackspace();
        }}
      ><Icon name="backspace" size={16} /></button>
      <button class="quiet" style="height: 38px; box-sizing: border-box" onclick={() => (textBar = false)}>{t("取消")}</button>
      <button class="primary" style="height: 38px" disabled={!text} onclick={send}>{t("发送")}</button>
    </div>
  {/if}

  {#if showRegions}
    <div class="outlines" class:modal={outlineModal} aria-hidden="true" {@attach shown}>
      {#each outlines as r, i (i)}
        <div style="left: {r.x}px; top: {r.y}px; width: {r.width}px; height: {r.height}px"></div>
      {/each}
    </div>
  {/if}
</div>

<style>
  /* Menus and dialogs follow the theme over the dimmed game. */
  .game {
    --seg-on: #ffffff;
    --rail: rgba(24, 24, 22, 0.14);
    --off: rgba(24, 24, 22, 0.2);
    --knob: #ffffff;
    --danger-fill: #c8392e;
    position: relative;
    height: 100%;
    overflow: hidden;
    display: grid;
    place-items: center;
    color: var(--fg);
  }
  :global(:root[data-theme="dark"]) .game {
    --seg-on: #38383c;
    --rail: rgba(255, 255, 255, 0.14);
    --off: rgba(255, 255, 255, 0.2);
    --knob: #ececea;
  }
  /* Bars that sit on the game itself, with no dimming, stay dark. */
  .over {
    --panel: #1e1e20;
    --line: rgba(255, 255, 255, 0.08);
    --fg: #ececea;
    --fg2: #a9a9a5;
    --fg3: #8f8f8b;
    --field: rgba(255, 255, 255, 0.07);
    --hover: rgba(255, 255, 255, 0.05);
    --danger: #ff8b7e;
    color-scheme: dark;
    color: var(--fg);
  }
  .camera {
    position: absolute;
    z-index: 100;
    pointer-events: none;
    border-radius: 16px;
    background: black;
    outline: 1px solid #555;
  }
  .scene {
    position: relative;
    overflow: hidden;
    container-type: inline-size;
    background: radial-gradient(70% 50% at 25% 18%, #ffe7b8 0%, rgba(255, 231, 184, 0) 70%),
      radial-gradient(26% 52% at 40% 76%, rgba(255, 255, 255, 0.28) 0%, rgba(255, 255, 255, 0) 70%),
      radial-gradient(80% 60% at 85% 85%, #1f6fa8 0%, rgba(31, 111, 168, 0) 70%),
      linear-gradient(165deg, #a8dbf2 0%, #5ba9d6 55%, #2c6e9e 100%);
  }
  .game:has(.scene) {
    background: #000;
  }
  .f-fit {
    width: min(100%, 133.334vh);
    aspect-ratio: 4 / 3;
  }
  .f-int {
    width: 640px;
    height: 448px;
  }
  .f-stretch {
    width: 100%;
    height: 100%;
  }
  .say {
    position: absolute;
    left: 3cqw;
    right: 3cqw;
    bottom: 2.6cqw;
    padding: 1.6cqw 2.4cqw 2cqw;
    border-radius: 0.8cqw;
    background: rgba(10, 26, 46, 0.58);
    border: 1px solid rgba(255, 255, 255, 0.2);
  }
  .say .who {
    font-size: max(11px, 1.5cqw);
    color: #ffe1b0;
    margin-bottom: 0.6cqw;
  }
  .say .line {
    font-size: max(13px, 2.2cqw);
    line-height: 1.6;
    color: #fff;
  }
  .fps {
    position: absolute;
    top: 12px;
    left: 12px;
    padding: 3px 8px;
    border-radius: 6px;
    background: rgba(0, 0, 0, 0.6);
    color: #fff;
    font-variant-numeric: tabular-nums;
  }
  .damage-hud {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .damage-hud .fps-reading {
    border-right: 1px solid rgba(255, 255, 255, 0.24);
    padding-right: 8px;
  }
  .damage-ratio {
    min-width: 4ch;
    text-align: right;
  }
  .damage-ratio.producer { color: #f4a8bb; }
  .damage-ratio.upscale { color: #8dc5ff; }
  /* A transparent webview cannot blur the native view below, so the menu dims it instead. */
  .scrim {
    position: absolute;
    inset: 0;
    display: grid;
    place-items: center;
    background: rgba(0, 0, 0, 0.55);
  }
  /* While leaving, stay above the controls that come back. */
  .scrim:global([inert]) { z-index: 1; }
  .panel {
    scale: calc(1 - var(--away, 0) * 0.03);
    width: 320px;
    box-sizing: border-box;
    border-radius: 16px;
    background: var(--panel);
    color: var(--fg);
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.5), 0 2px 8px rgba(0, 0, 0, 0.3);
  }
  .panel h2 {
    margin: 0;
    font-size: 15px;
    line-height: 1.4;
    font-weight: 600;
  }
  .game:not(.phone) .pause {
    display: flex;
    flex-direction: column;
    max-height: calc(100vh - 32px);
  }
  .pause .middle {
    overflow-y: auto;
  }
  .title {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }
  .vol {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .head {
    padding: 20px 20px 12px;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }
  .sub {
    font-size: 12px;
    color: var(--fg3);
  }
  .rows {
    padding: 0 20px 8px;
    display: flex;
    flex-direction: column;
  }
  .group {
    padding: 6px 10px;
    display: flex;
    flex-direction: column;
  }
  .confirm {
    padding: 24px 20px 20px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .confirm h2 {
    font-size: 17px;
  }
  .confirm p {
    margin: 0;
    font-size: 13px;
    line-height: 1.6;
    color: var(--fg2);
  }
  .panel .primary,
  .panel .secondary,
  .danger-btn {
    height: 40px;
    border-radius: 20px;
  }
  .danger-btn {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
    height: 40px;
    border-radius: 20px;
    background: var(--danger-fill);
    color: #fff;
    font-size: 14px;
    font-weight: 500;
    cursor: pointer;
  }
  .danger-btn:hover {
    filter: brightness(1.08);
  }
  .prow {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    min-height: 44px;
    font-size: 13px;
  }
  .pselect {
    max-width: 164px;
    min-width: 120px;
    padding: 8px 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font: inherit;
    font-size: 13px;
  }
  .pselect:focus-visible {
    outline: 2px solid #8fb0f5;
    outline-offset: 2px;
  }
  .seg {
    isolation: isolate;
    display: inline-flex;
    padding: 2px;
    border-radius: 9px;
    background: var(--field);
    gap: 2px;
  }
  .seg button {
    all: unset;
    position: relative;
    transition: color var(--motion-base) ease;
    box-sizing: border-box;
    height: 28px;
    padding: 0 10px;
    border-radius: 7px;
    font-size: 12.5px;
    color: var(--fg2);
    cursor: pointer;
    white-space: nowrap;
  }
  .seg button:hover {
    color: var(--fg);
  }
  .seg button.on {
    color: var(--fg);
    font-weight: 500;
  }
  .seg button.on::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    border-radius: inherit;
    background: var(--seg-on);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.25);
  }
  .sw {
    all: unset;
    box-sizing: border-box;
    position: relative;
    flex: 0 0 auto;
    width: 40px;
    height: 24px;
    border-radius: 12px;
    background: var(--off);
    cursor: pointer;
    transition: background var(--motion-fast) ease;
  }
  .sw::after {
    content: "";
    position: absolute;
    top: 3px;
    left: 3px;
    width: 18px;
    height: 18px;
    border-radius: 9px;
    background: var(--knob);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.3);
    transition: transform var(--motion-fast) ease;
  }
  .sw.on {
    background: var(--accent-fill);
  }
  .sw.on::after {
    transform: translateX(16px);
    background: var(--on-accent);
  }
  .ibtn {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    width: 32px;
    height: 32px;
    display: grid;
    place-items: center;
    border-radius: 16px;
    color: var(--fg2);
    cursor: pointer;
  }
  .ibtn:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .ibtn.on {
    color: var(--danger);
  }
  .slider {
    position: relative;
    width: 132px;
    height: 28px;
    flex: 0 0 auto;
  }
  .slider-in {
    position: absolute;
    top: 0;
    bottom: 0;
    left: 7px;
    right: 7px;
  }
  .rail {
    position: absolute;
    left: 0;
    right: 0;
    top: 50%;
    height: 4px;
    margin-top: -2px;
    border-radius: 2px;
    background: var(--rail);
    overflow: hidden;
  }
  .rfill {
    height: 100%;
    background: var(--fg);
  }
  .thumb {
    position: absolute;
    top: 50%;
    width: 14px;
    height: 14px;
    margin: -7px 0 0 -7px;
    border-radius: 7px;
    background: #fff;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.45);
  }
  .slider.muted .rfill,
  .slider.muted .thumb {
    background: var(--fg3);
  }
  .slider input {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    margin: 0;
    opacity: 0;
    cursor: pointer;
  }
  .slider:has(input:focus-visible) .thumb {
    outline: 2px solid #8fb0f5;
    outline-offset: 2px;
  }
  .qrow {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    height: 36px;
    padding: 0 10px;
    border-radius: 8px;
    font-size: 13px;
    color: var(--fg2);
    cursor: pointer;
  }
  .qrow:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .qrow .end {
    margin-left: auto;
    color: var(--fg3);
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .low-battery {
    color: var(--danger);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .disc-section {
    padding: 8px 14px 10px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .disc-head {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 14px;
    min-width: 0;
  }
  .disc-current {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 12px;
  }
  .disc-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .disc-chip {
    all: unset;
    box-sizing: border-box;
    padding: 5px 10px;
    border-radius: 999px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12px;
    cursor: pointer;
    transition: background-color var(--motion-fast) ease, color var(--motion-fast) ease;
  }
  .disc-chip:hover:not(:disabled) {
    background: var(--sel);
    color: var(--fg);
  }
  .disc-chip.on {
    background: var(--accent-fill);
    color: var(--on-accent);
    font-weight: 500;
  }
  .disc-chip.add {
    border: 1px dashed var(--line);
    background: transparent;
  }
  .disc-chip:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .disc-error {
    margin: 0;
    padding: 2px 0 0;
    font-size: 12px;
    color: var(--danger);
  }
  .disc-bar {
    position: absolute;
    top: max(10px, var(--safe-top));
    left: 50%;
    transform: translateX(-50%);
    z-index: 25;
    max-width: calc(100% - max(24px, var(--safe-left) + var(--safe-right) + 24px));
    padding: 5px 8px;
    border-radius: 999px;
    display: flex;
    align-items: center;
    gap: 6px;
    box-sizing: border-box;
  }
  .disc-bar-drive {
    flex: 0 0 auto;
    padding-left: 4px;
    font-size: 12px;
    color: var(--fg2);
  }
  .disc-bar-chips {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: 0 1 auto;
    min-width: 0;
    overflow-x: auto;
    scrollbar-width: none;
  }
  .disc-bar-chips::-webkit-scrollbar {
    display: none;
  }
  .disc-bar-btn {
    all: unset;
    box-sizing: border-box;
    height: 28px;
    padding: 0 10px;
    border-radius: 999px;
    background: var(--field);
    color: var(--fg);
    font-size: 12px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    white-space: nowrap;
  }
  .disc-bar-btn:hover:not(:disabled) {
    background: var(--sel);
  }
  .disc-bar-btn.on {
    background: var(--accent-fill);
    color: var(--on-accent);
    font-weight: 600;
  }
  .disc-bar-btn.add {
    width: 28px;
    padding: 0;
    color: var(--fg2);
  }
  .disc-bar-btn:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .disc-bar-close {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    width: 26px;
    height: 26px;
    border-radius: 999px;
    color: var(--fg3);
    display: grid;
    place-items: center;
    cursor: pointer;
  }
  .disc-bar-close:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .disc-bar-name {
    min-width: 0;
    max-width: 180px;
    font-size: 11px;
    color: var(--fg3);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 0 4px;
  }
  @media (max-width: 560px) {
    .disc-bar-name {
      display: none;
    }
  }
  .disc-bar-err {
    position: absolute;
    top: calc(max(10px, var(--safe-top)) + 44px);
    left: 50%;
    transform: translateX(-50%);
    z-index: 25;
    padding: 6px 12px;
    border-radius: 10px;
    color: var(--danger);
    font-size: 12px;
    max-width: calc(100% - 32px);
  }
  .sep {
    height: 1px;
    background: var(--line);
  }
  .float {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    top: 16px;
    right: 16px;
    width: 40px;
    height: 40px;
    display: grid;
    place-items: center;
    border-radius: 20px;
    background: rgba(18, 18, 20, 0.58);
    backdrop-filter: blur(16px) saturate(1.2);
    border: 1px solid rgba(255, 255, 255, 0.1);
    color: rgba(255, 255, 255, 0.9);
    cursor: pointer;
  }
  .float:hover {
    background: rgba(40, 40, 44, 0.72);
  }
  .surface {
    background: var(--panel);
    color: var(--fg);
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.5), 0 2px 8px rgba(0, 0, 0, 0.3);
  }
  .textbar {
    position: absolute;
    left: 50%;
    bottom: 28px;
    transform: translateX(-50%);
    width: min(520px, calc(100% - 32px));
    border-radius: 999px;
    padding: 6px;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .phone .textbar {
    top: max(12px, var(--safe-top));
    bottom: auto;
    width: min(520px, calc(100% - max(32px, var(--safe-left) + var(--safe-right) + 24px)));
  }
  .kbd {
    flex: 0 0 auto;
    width: 36px;
    display: grid;
    place-items: center;
    color: var(--fg3);
  }
  .text {
    all: unset;
    flex: 1;
    min-width: 0;
    height: 38px;
    padding: 0 8px;
    font-size: 15px;
    color: var(--fg);
  }
  .text-key {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    width: 38px;
    height: 38px;
    border-radius: 19px;
    display: grid;
    place-items: center;
    color: var(--fg2);
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .text-key:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .text-key:active {
    background: var(--field);
    color: var(--fg);
  }
  .text-key:focus-visible {
    outline: 2px solid #8fb0f5;
    outline-offset: 2px;
  }
  .shot-notice {
    position: absolute;
    left: 50%;
    top: max(14px, var(--safe-top));
    z-index: 30;
    transform: translateX(-50%);
    max-width: calc(100% - 32px);
    padding: 7px 14px;
    border-radius: 16px;
    background: rgba(20, 20, 22, 0.78);
    backdrop-filter: blur(12px);
    -webkit-backdrop-filter: blur(12px);
    border: 1px solid rgba(255, 255, 255, 0.12);
    color: rgba(255, 255, 255, 0.92);
    font-size: 12px;
    text-align: center;
    pointer-events: none;
  }
  .recall-hint {
    position: absolute;
    left: 50%;
    bottom: calc(18px + var(--safe-bottom));
    transform: translateX(-50%);
    max-width: calc(100% - 32px);
    padding: 7px 14px;
    border-radius: 16px;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 2px;
    text-align: center;
    background: rgba(20, 20, 22, 0.78);
    backdrop-filter: blur(12px);
    -webkit-backdrop-filter: blur(12px);
    border: 1px solid rgba(255, 255, 255, 0.12);
    color: rgba(255, 255, 255, 0.92);
    font-size: 12px;
    white-space: nowrap;
    pointer-events: none;
  }
  .primary:focus-visible,
  .secondary:focus-visible,
  .danger-btn:focus-visible,
  .seg button:focus-visible,
  .sw:focus-visible,
  .ibtn:focus-visible,
  .qrow:focus-visible,
  .float:focus-visible {
    outline: 2px solid #8fb0f5;
    outline-offset: 2px;
  }
  .pop {
    animation: pop var(--motion-base) ease;
  }
  @keyframes pop {
    from {
      opacity: 0;
      transform: scale(0.97);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  .fade {
    animation: fade var(--motion-base) ease;
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  /* Phone (landscape): the menu is a side sheet clearing camera cutouts, with larger targets. */
  .phone .scrim {
    place-items: stretch;
  }
  .phone .panel {
    --panel-w: 300px;
    scale: none;
    translate: calc(var(--away, 0) * 32px);
    position: absolute;
    top: 0;
    right: 0;
    bottom: 0;
    width: min(100%, calc(var(--panel-w) + max(var(--safe-right), var(--drawer-inset, 0px))));
    padding-right: max(var(--safe-right), var(--drawer-inset, 0px));
    padding-bottom: var(--safe-bottom);
    display: flex;
    flex-direction: column;
    border: none;
    border-radius: 16px 0 0 16px;
    box-shadow: -16px 0 48px rgba(0, 0, 0, 0.45);
  }
  .phone .panel.left {
    translate: calc(var(--away, 0) * -32px);
    left: 0;
    right: auto;
    width: min(100%, calc(var(--panel-w) + max(var(--safe-left), var(--drawer-inset, 0px))));
    padding-left: max(var(--safe-left), var(--drawer-inset, 0px));
    padding-right: 0;
    border-radius: 0 16px 16px 0;
    box-shadow: 16px 0 48px rgba(0, 0, 0, 0.45);
  }
  .panel.gamepad {
    max-height: min(620px, calc(100vh - 48px));
    display: flex;
    flex-direction: column;
  }
  .game:not(.phone) .panel.gamepad {
    width: min(680px, calc(100vw - 48px));
  }
  .phone .panel.gamepad {
    --panel-w: 420px;
    max-height: none;
  }
  .game:not(.phone) .panel.radial {
    height: 448px;
  }
  .panel.gamepad .gp-head {
    flex: none;
    flex-direction: row;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    border-bottom: 1px solid var(--line);
    padding: 12px 16px;
  }
  .panel.gamepad .gp-head .primary {
    height: 34px;
    min-width: 72px;
    padding: 0 18px;
    border-radius: 999px;
    font-size: 13px;
    flex: none;
  }
  .phone .panel.gamepad .gp-head .primary {
    height: 36px;
    min-width: 78px;
    padding: 0 20px;
    font-size: 14px;
  }
  .gp-head-left {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .gp-head-left h2 {
    margin: 0;
    font-size: 16px;
    font-weight: 600;
    white-space: nowrap;
  }
  .gp-back {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    padding: 4px 6px 4px 2px;
    color: var(--accent);
  }
  .gp-body {
    padding: 12px 14px 16px;
    overflow-y: auto;
    /* The desktop panel has a maximum height, but no fixed height. */
    flex: 1 1 auto;
    min-height: 0;
  }
  .gp-body.gp-picking {
    padding: 0;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .phone .head {
    padding: 14px 16px 10px;
    gap: 8px;
    border-bottom: 1px solid var(--line);
  }
  .toggle-chips {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 6px;
    padding: 8px 0 6px;
  }
  .tchip {
    all: unset;
    box-sizing: border-box;
    height: 36px;
    padding: 0 6px;
    border-radius: 10px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12px;
    font-weight: 500;
    display: grid;
    place-items: center;
    text-align: center;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
    transition: background-color var(--motion-fast) ease, color var(--motion-fast) ease;
  }
  .tchip:active {
    background: var(--sel);
  }
  .tchip.on {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .action-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    padding: 10px 16px;
  }
  .atile {
    all: unset;
    box-sizing: border-box;
    height: 40px;
    padding: 0 10px;
    border-radius: 10px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12.5px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .atile:active {
    background: var(--sel);
    color: var(--fg);
  }
  .atile :global(svg) {
    flex: 0 0 auto;
    opacity: 0.85;
  }
  .foot-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 16px;
  }
  .foot-exit {
    all: unset;
    box-sizing: border-box;
    flex: 1;
    height: 42px;
    padding: 0 12px;
    border-radius: 21px;
    background: var(--field);
    color: var(--fg);
    font-size: 14px;
    font-weight: 500;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    white-space: nowrap;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .foot-exit:active {
    background: var(--sel);
  }
  :global([data-menu="cards"]) .panel:is(.confirm, .gamepad) {
    border: none;
    border-radius: 30px;
    box-shadow: var(--shadow), 0 20px 52px #0003;
    overflow: hidden;
  }
  :global([data-menu="cards"]) .panel.confirm .quit-action {
    background: color-mix(in srgb, var(--danger) 10%, var(--panel));
    color: var(--danger);
  }
  :global([data-menu="cards"]) .panel.confirm .quit-action:hover { background: var(--danger-fill); color: white; }
  :global([data-menu="cards"]) .game:not(.phone) .panel.radial {
    width: min(520px, calc(100vw - 48px));
  }
  :global([data-menu="cards"]) .game:not(.phone) .panel.controller {
    width: min(944px, calc(100vw - 48px));
    height: min(740px, calc(100vh - 48px));
    max-height: none;
  }
  :global([data-menu="cards"]) .game:not(.phone) .panel.gamepad .gp-head {
    padding: 18px 24px 12px;
    border-bottom: 0;
  }
  :global([data-menu="cards"]) .gp-head-left { gap: 14px; }
  :global([data-menu="cards"]) .gp-back {
    gap: 4px;
    padding: 0 12px;
    min-height: 34px;
    background: var(--control-fill);
    border-radius: 99px;
  }
  :global([data-menu="cards"]) .gp-back:hover { background: var(--sel); }
  :global([data-menu="cards"]) .gp-body { container-type: inline-size; }
  :global([data-menu="cards"]) .game:not(.phone) .gp-body:not(.gp-picking) { padding: 10px 24px 24px; }
  :is(.floatingMenu, .drawer) .pselect { background: var(--control-fill); border: 0; border-radius: 99px; }

  .game:not(.phone) .panel:not(.floatingMenu, .gamepad) { max-height: calc(100% - 32px); overflow-y: auto; }
  .panel.floatingMenu {
    /* Leave room inside the scroller for the primary button's shadow. */
    width: min(528px, 100vw);
    padding: 22px 24px;
    max-height: 100vh;
    overflow-y: auto;
    scrollbar-width: none;
    border: none;
    background: transparent;
    box-shadow: none;
    border-radius: 0;
  }
  .panel.floatingMenu::-webkit-scrollbar {
    display: none;
  }
  .floatingMenu .head {
    padding: 24px 28px 8px;
    background: var(--panel);
    border-radius: var(--panel-radius) var(--panel-radius) 0 0;
  }
  .floatingMenu h2 { font-size: 20px; overflow-wrap: anywhere; text-wrap: balance; }
  .floatingMenu .middle { display: contents; }
  .floatingMenu .sep { display: none; }
  .floatingMenu .rows {
    background: var(--panel);
    box-shadow: 0 -2px var(--panel);
    border-radius: 0 0 var(--panel-radius) var(--panel-radius);
    padding: 0 28px 16px;
  }
  .floatingMenu .rows:has(~ .rows) { border-radius: 0; padding-bottom: 0; }
  .floatingMenu .disc-section { background: var(--panel); margin-top: 14px; border-radius: 24px; }
  :is(.floatingMenu, .drawer) .seg { background: var(--control-fill); padding: 4px; }
  :is(.floatingMenu, .drawer) .seg, :is(.floatingMenu, .drawer) .seg button { border-radius: 99px; }
  :is(.floatingMenu, .drawer) .atile, :is(.floatingMenu, .drawer) .tchip:not(.on) {
    background: var(--control-fill);
    color: var(--fg);
  }
  :is(.floatingMenu, .drawer) .atile:hover { background: var(--sel); }
  :is(.floatingMenu, .drawer) .atile:active { background: var(--accent-fill); color: var(--on-accent); }
  :is(.floatingMenu, .drawer) .atile :global(svg) { width: 18px; height: 18px; }
  .floatingMenu .prow { min-height: 48px; }
  .floatingMenu .foot-resume { flex: 2.4; }

  .floatingMenu .slider:not(.muted) :is(.thumb, .rfill) { background: var(--accent); }
  .floatingMenu .action-grid {
    margin-block: 14px;
    padding: 12px;
    border-radius: var(--panel-radius);
    background: var(--panel);
    grid-template-columns: repeat(auto-fit, minmax(68px, 1fr));
  }
  .floatingMenu .atile {
    height: auto;
    min-height: 70px;
    border-radius: 20px;
    padding: 8px 4px;
    white-space: normal;
    text-align: center;
    flex-direction: column;
    overflow-wrap: anywhere;
  }
  .floatingMenu .foot-bar { padding: 0; gap: 14px; }
  .floatingMenu .foot-exit { background: var(--panel); }
  .floatingMenu .foot-exit:hover { background: var(--control-fill); }
  .floatingMenu .foot-exit:active { background: var(--sel); }
  .floatingMenu .foot-bar button { height: 52px; border-radius: 26px; }
  /* On short desktop windows put shortcuts beside the settings card. */
  @media (min-width: 600px) and (max-height: 630px) {
    .panel.floatingMenu {
      display: grid;
      grid-template-columns: minmax(0, 1.6fr) minmax(0, 1fr);
      column-gap: 14px;
      width: min(728px, 100vw);
    }
    .floatingMenu h2 { font-size: 18px; }
    .floatingMenu .head { grid-column: 1; padding: 18px 20px 8px; border-radius: 28px 28px 0 0; }
    .floatingMenu .rows { grid-column: 1; padding-inline: 20px; }
    .floatingMenu .prow { min-height: 42px; flex-wrap: wrap; gap: 6px; }
    .floatingMenu .action-grid {
      grid-column: 2;
      grid-row: 1 / 4;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      grid-auto-rows: 1fr;
      margin: 0;
    }
    .floatingMenu .atile:last-child:nth-child(odd) { grid-column: 1 / -1; flex-direction: row; }
    .floatingMenu .disc-section, .floatingMenu .foot-bar { grid-column: 1 / -1; }
    .floatingMenu .foot-bar { padding-top: 14px; }
  }
  @media (min-width: 600px) and (max-height: 465px) {
    .panel.floatingMenu { padding-block: 12px 20px; }
    .floatingMenu .head { padding-block: 12px 4px; }
    .floatingMenu .rows { padding-bottom: 8px; }
    .floatingMenu .prow { min-height: 38px; }
    .floatingMenu .foot-bar { padding-top: 10px; }
    .floatingMenu .foot-bar button { height: 44px; }
  }
  .foot-resume {
    flex: 1.5;
  }
  .tchip:focus-visible,
  .atile:focus-visible,
  .foot-exit:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .phone .title {
    flex-direction: row;
    align-items: baseline;
    gap: 10px;
  }
  .phone .title h2 {
    flex: 1;
    min-width: 0;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .phone .title .sub {
    flex: 0 0 auto;
  }
  .phone .vol {
    flex: 1 1 auto;
    min-width: 0;
    gap: 4px;
  }
  .phone .middle {
    flex: 1 1 0;
    min-height: 0;
    overflow-y: auto;
    scrollbar-width: none;
  }
  .phone .middle::-webkit-scrollbar {
    display: none;
  }
  .phone .rows {
    padding: 0 16px 6px;
  }
  .phone .prow {
    min-height: 52px;
    font-size: 14px;
  }
  .phone .prow > span {
    white-space: nowrap;
    flex: 0 0 auto;
  }
  .phone .seg {
    border-radius: 11px;
  }
  .phone .seg button {
    height: 36px;
    padding: 0 12px;
    border-radius: 9px;
    font-size: 13px;
  }
  .phone .seg.compact button {
    padding: 0 8px;
    font-size: 12.5px;
  }
  .phone .ibtn {
    width: 44px;
    height: 44px;
    border-radius: 22px;
  }
  .phone .slider {
    flex: 1 1 auto;
    width: auto;
    min-width: 0;
    height: 44px;
  }
  .phone .qrow {
    height: 48px;
    padding: 0 12px;
    border-radius: 10px;
    font-size: 14px;
  }
  .phone .panel .primary,
  .phone .panel .secondary,
  .phone .danger-btn {
    height: 48px;
    border-radius: 24px;
    font-size: 15px;
  }
  .phone .confirm {
    padding: 22px 16px 12px;
  }
  .phone .confirm h2 {
    font-size: 18px;
  }
  .phone .confirm p {
    margin-top: 6px;
    font-size: 14px;
  }
  /* Landscape phones: widen the side drawer and tighten row heights so settings breathe without heavy scrolling. */
  @media (max-height: 540px) and (min-width: 540px) {
    .phone .panel {
      --panel-w: min(364px, 46vw);
    }
    .phone .head {
      padding: 10px 16px 8px;
    }
    .phone .rows {
      padding: 2px 16px 4px;
    }
    .phone .prow {
      min-height: 38px;
      font-size: 13px;
    }
    .phone .seg button {
      height: 28px;
      padding: 0 10px;
      font-size: 12px;
    }
    .phone .seg.compact button {
      padding: 0 8px;
      font-size: 12px;
    }
    .phone .ibtn {
      width: 34px;
      height: 34px;
      border-radius: 17px;
    }
    .phone .slider {
      height: 34px;
    }
    .phone .toggle-chips {
      padding: 6px 0 4px;
    }
    .phone .tchip {
      height: 32px;
      border-radius: 8px;
      font-size: 12px;
    }
    .phone .action-grid {
      padding: 8px 16px;
      gap: 6px;
    }
    .phone .atile {
      height: 34px;
      border-radius: 8px;
      font-size: 12px;
    }
    .phone .foot-bar {
      padding: 8px 16px;
    }
    .phone .foot-exit,
    .phone .panel .primary,
    .phone .panel .secondary,
    .phone .danger-btn {
      height: 36px;
      border-radius: 18px;
      font-size: 13.5px;
    }
  }
  /* Tablets (iPad & Android tablets): give the side drawer comfortable room. */
  @media (min-width: 760px) and (min-height: 600px) {
    .phone .panel {
      --panel-w: 368px;
    }
    .phone .head {
      padding: 18px 20px 14px;
    }
    .phone .rows {
      padding: 4px 20px 8px;
    }
    .phone .action-grid {
      padding: 12px 20px;
    }
    .phone .foot-bar {
      padding: 12px 20px;
    }
    .phone .disc-section {
      padding: 10px 20px;
    }
  }
  /* Keep the floating drawer clear of the camera on either swipe edge. */
  .phone .panel.drawer {
    --edge: max(var(--safe-right), var(--drawer-inset, 0px));
    --space: 14px;
    top: max(var(--space), var(--safe-top));
    bottom: max(var(--space), var(--safe-bottom));
    right: calc(var(--space) + var(--edge));
    padding: 0;
    width: min(380px, calc(100% - var(--edge) - var(--space) * 2));
    border-radius: 34px;
    box-shadow: 0 18px 52px #0004;
    overflow: hidden;
  }
  .phone .panel.drawer.left {
    --edge: max(var(--safe-left), var(--drawer-inset, 0px));
    left: calc(var(--space) + var(--edge));
    right: auto;
  }
  .phone .panel.drawer.confirm { padding: 24px 20px 16px; overflow-y: auto; }
  .phone .panel.drawer.gamepad { width: min(420px, calc(100% - var(--edge) - var(--space) * 2)); }
  .phone .drawer .head { padding: 18px 20px 10px; border: 0; }
  .phone .drawer .title { flex-direction: column; align-items: stretch; gap: 2px; }
  .phone .drawer .title h2 { flex: auto; font-size: 17px; }
  .phone .drawer .action-grid {
    grid-template-columns: repeat(4, minmax(0, 1fr));
    padding: 4px 16px;
    gap: 8px;
  }
  .phone .drawer .action-grid:has(.atile:nth-child(6):last-child) {
    grid-template-columns: repeat(3, minmax(0, 1fr));
  }
  .phone .drawer .atile {
    flex-direction: column;
    height: auto;
    min-height: 64px;
    border-radius: 20px;
    gap: 6px;
    padding: 6px 3px;
    white-space: normal;
    overflow-wrap: anywhere;
    text-align: center;
  }
  .phone .drawer .atile:nth-child(7):last-child { grid-column: span 2; }
  .phone .drawer .toggle-chips { padding: 8px 16px 12px; }
  .phone .drawer .tchip {
    min-height: 40px;
    height: auto;
    padding-block: 6px;
    border-radius: 20px;
    white-space: normal;
    overflow-wrap: anywhere;
  }
  .phone .drawer .rows { padding-inline: 16px; }
  .phone .drawer .prow { min-height: 46px; gap: 6px; flex-wrap: wrap; }
  :global(.phone .rows .settings-disclosure) .prow {
    min-height: 52px;
    flex-wrap: nowrap;
    gap: 6px;
  }
  :global(.phone .rows .settings-disclosure) .prow > span {
    max-width: 38%;
    white-space: normal;
  }
  .phone .drawer .seg { max-width: 100%; flex-wrap: wrap; }
  .phone .drawer .seg button { border-radius: 99px; }
  .phone .drawer .sep { display: none; }
  .phone .drawer .foot-bar {
    flex: none;
    padding: 8px;
    margin: 4px 10px 10px;
    border-radius: 99px;
    box-shadow: var(--shadow);
  }
  .phone .drawer .foot-exit { background: var(--control-fill); }
  .phone .drawer .foot-bar button { min-height: 46px; border-radius: 99px; }
  .phone .drawer .foot-resume { box-shadow: var(--button-shadow); }
  @media (max-height: 450px) {
    .phone .drawer .head { padding-block: 10px 6px; }
    .phone .drawer .title { flex-direction: row; align-items: baseline; gap: 8px; }
    .phone .drawer .atile { min-height: 54px; border-radius: 16px; }
    .phone .drawer .toggle-chips { padding-block: 6px; }
    .phone .drawer .tchip { min-height: 36px; }
    .phone .drawer .foot-bar { padding: 6px; margin-block: 4px 8px; }
  }
  @media (max-height: 380px) {
    .phone .panel.drawer { --space: 6px; }
    .phone .drawer .head { padding-block: 8px; }
    .phone .drawer .atile { min-height: 52px; }
    .phone .drawer .foot-bar { margin-bottom: 4px; padding: 4px; }
  }
  .phone .fps {
    top: 10px;
    left: calc(10px + var(--safe-left));
    padding: 2px 7px;
    font-size: 11px;
  }
  .hud {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    width: 168px;
    padding: 9px 10px 10px;
    border-radius: 8px;
    background: rgba(8, 8, 10, 0.6);
    backdrop-filter: blur(8px);
    -webkit-backdrop-filter: blur(8px);
    color: #f0f0f0;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .hud.mini {
    width: auto;
    padding: 4px 9px;
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .hud svg {
    display: block;
    margin: 6px 0;
  }
  .hud-fps {
    display: flex;
    align-items: baseline;
    gap: 6px;
  }
  .hud-fps span {
    font-size: 20px;
    font-weight: 500;
    font-variant-numeric: tabular-nums;
  }
  .hud-fps small,
  .hud-row span:first-child {
    font-size: 11px;
    color: rgba(255, 255, 255, 0.62);
  }
  .hud-row {
    display: flex;
    justify-content: space-between;
    font-size: 11px;
    line-height: 17px;
    font-variant-numeric: tabular-nums;
  }
  .loading {
    position: absolute;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 18px;
    pointer-events: none;
  }
  .loading button {
    pointer-events: auto;
    height: 30px;
    padding: 0 14px;
    font-size: 12px;
  }
  .spinner {
    width: 28px;
    height: 28px;
    border-radius: 50%;
    border: 2.5px solid rgba(255, 255, 255, 0.16);
    border-top-color: rgba(255, 255, 255, 0.8);
    animation: spin 0.9s linear infinite;
  }
  .loading-msg {
    font-size: 13px;
    color: rgba(255, 255, 255, 0.68);
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .spinner {
      animation-duration: 2.4s;
    }
  }
  .quitting {
    position: absolute;
    top: max(12px, env(safe-area-inset-top));
    left: 50%;
    transform: translateX(-50%);
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 4px 4px 12px;
    border-radius: 10px;
    font-size: 12px;
    white-space: nowrap;
  }
  .network {
    /* Half the screen is all that `left: 50%` would leave for the text. */
    inset-inline: 12px;
    width: fit-content;
    max-width: 420px;
    margin-inline: auto;
    transform: none;
    white-space: normal;
  }
  .quitting span {
    margin-right: 4px;
    color: var(--fg2);
  }
  .quitting button {
    height: 28px;
    padding: 0 12px;
    font-size: 12px;
    letter-spacing: 0.02em;
    white-space: nowrap;
  }
  .quitting.network button {
    flex: none;
    height: 44px;
  }
  .quitting.network button {
    height: 44px;
    font-size: 14px;
  }
  .grip {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    right: max(var(--safe-right), var(--grip-inset, 0px));
    top: 50%;
    transform: translateY(-50%);
    width: 44px;
    height: 88px;
    display: grid;
    place-items: center;
    cursor: pointer;
  }
  .grip.left {
    left: max(var(--safe-left), var(--grip-inset, 0px));
    right: auto;
  }
  .grip span {
    display: block;
    width: 4px;
    height: 36px;
    border-radius: 2px;
    background: rgba(255, 255, 255, 0.32);
    box-shadow: 0 0 0 1px rgba(0, 0, 0, 0.2);
  }
  .grip:active span {
    background: rgba(255, 255, 255, 0.6);
  }
  .grip:focus-visible {
    outline: 2px solid #8fb0f5;
    outline-offset: 1px;
  }
  .back {
    position: absolute;
    left: 0;
    top: 50%;
    width: 34px;
    height: 76px;
    margin-top: -38px;
    border-radius: 0 38px 38px 0;
    background: rgba(236, 236, 234, 0.92);
    color: #141415;
    display: grid;
    place-items: center;
    padding-right: 4px;
    box-sizing: border-box;
    animation: back 0.5s var(--ease-enter);
  }
  .back.right {
    left: auto;
    right: 0;
    border-radius: 38px 0 0 38px;
    padding-right: 0;
    padding-left: 4px;
    animation: back-right 0.5s var(--ease-enter);
  }
  .back.right :global(svg) {
    transform: rotate(180deg);
  }
  @keyframes back {
    from {
      transform: translateX(-34px);
    }
    to {
      transform: none;
    }
  }
  @keyframes back-right {
    from {
      transform: translateX(34px);
    }
    to {
      transform: none;
    }
  }
  .slide {
    animation: slide var(--motion-base) ease;
  }
  .slide.left {
    animation: slide-left var(--motion-base) ease;
  }
  @keyframes slide {
    from {
      opacity: 0;
      transform: translateX(32px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  @keyframes slide-left {
    from {
      opacity: 0;
      transform: translateX(-32px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  .sub-val {
    font-size: 12px;
    color: var(--fg2);
  }
  .outlines {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }
  .outlines.modal {
    box-shadow: inset 0 0 0 3px rgba(255, 64, 160, 0.8);
  }
  .outlines div {
    position: absolute;
    box-sizing: border-box;
    border: 2px dashed rgba(255, 64, 160, 0.9);
  }
  @media (prefers-reduced-motion: reduce) {
    .pop,
    .fade,
    .slide,
    .back {
      animation: none;
    }
    .sw,
    .sw::after {
      transition: none;
    }
  }
</style>
