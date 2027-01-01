import { waitForLaunchEdits } from "./locale-profiles";
import { launchSaveHint, remoteChoice } from "./save-sync-pass";
import { t } from "./i18n.svelte";
import { uploadMinutes } from "./play-sync.svelte";
import { androidStorage } from "./android-access.svelte";
import { call, inTauri, onHostEvent } from "./bridge";
import { captureFailure } from "./failures.svelte";
import { exitProblem, exitStatus, problemRoute, startProblem, type LaunchProblem, type LaunchRecovery } from "./launch-problem";
import { failureLabel } from "./report-form.svelte";
import { device } from "./device.svelte";
import { playback } from "./playback";
import {
  pauseGame,
  startGame,
  startNativeGame,
  type NativeFinished,
  stopGame,
  type GameFinished,
  type RunSummary,
} from "./host";

/**
 * A script started from the run page. It runs there, its console shown, until
 * it shows a frame or a dialog; then the game screen takes over.
 */
export type ScriptRun = {
  gameId: string;
  file: string;
  /** What it wrote to its console so far. */
  output: string;
  shown: boolean;
  result?: { exitCode: number; entries: number } | { error: string };
};
import { loadGameSetup, saveMissingFonts } from "./fake-settings";
import { explainJit, jit } from "./jit.svelte";
import { library } from "./library.svelte";
import { nav } from "./nav.svelte";
import { isCancelled, network, networkError, SAVES_CONFLICT, type SaveSides } from "./network.svelte";
import { prefs } from "./prefs.svelte";
import { missingRuntimeComponent } from "./redist";
import { checkLaunchSaves } from "./saves.svelte";
import {
  cloudSync,
  saveSetupProblem,
  getGameSyncInfo,
  resolveSyncCompat as resolveSyncCompatApi,
  resolveSyncCompatCloud as resolveSyncCompatCloudApi,
  resolveSyncConflict as resolveSyncConflictApi,
  resolveSyncConflictCloud as resolveSyncConflictCloudApi,
  syncGameSources,
  type CompatMismatch,
  type CompatResolution,
  type ConflictResolution,
  type GameSyncInfoView,
  type SetSyncOutcome,
  type SyncConflict,
  type SyncSource,
} from "./save-sync.svelte";

/** The launch page owns preparation and choices that must precede play. */
export type LaunchState = "prepare" | "conflict" | "unsupported" | "jit" | "jit-wait";

/** The user chose to play without JIT this session. */
let jitDeclined = false;

const UNSUPPORTED_PLATFORM = "此平台暂不支持启动";

const NO_GAME = "no game is running";

/** Calls a pause / stop command, ignoring that the game has already ended. */
function quiet(command: Promise<void>, name: string): Promise<void> {
  return command.catch((error: unknown) => {
    if (!String(error).includes(NO_GAME)) console.error(`${name} failed`, error);
  });
}

/**
 * Pausing the running game: the pause menu and a report opened during play
 * each hold a pause while they are open. Holds are counted and the host is
 * told once per change, after the current update, so moving from the pause
 * menu to the report does not resume the game in between.
 */
class Pauser {
  #holds = 0;
  #sent = false;
  #queued = false;

  /** Pauses until the returned release is called. */
  hold(): () => void {
    this.#holds += 1;
    this.#schedule();
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.#holds -= 1;
      this.#schedule();
    };
  }

  /** A new or ended game starts unpaused on the host. */
  reset(): void {
    this.#sent = false;
    this.#schedule();
  }

  #schedule(): void {
    if (this.#queued) return;
    this.#queued = true;
    queueMicrotask(() => {
      this.#queued = false;
      const paused = this.#holds > 0;
      if (paused === this.#sent || !inTauri) return;
      this.#sent = paused;
      void quiet(pauseGame(paused), "pause_game");
    });
  }
}

export const pauser = new Pauser();

/** The running game and the summary of each game's most recent run. */
class Runs {
  saveHint = $state<{ id: string; from: string } | null>(null);
  #hintTimer: ReturnType<typeof setTimeout> | undefined;

  hint(id: string, from: string | null) {
    clearTimeout(this.#hintTimer);
    this.saveHint = from === null ? null : { id, from };
    if (from !== null) this.#hintTimer = setTimeout(() => this.saveHint = null, 2500);
  }

  summaries = $state<Record<string, RunSummary | null>>({});
  /** The pause menu to restore when returning from an in-game report. */
  pauseAfterReport: string | null = null;
  takePauseAfterReport(id: string): boolean {
    if (this.pauseAfterReport !== id) return false;
    this.pauseAfterReport = null;
    return true;
  }

  /** The game the host is running (start_game returned and it has not finished). */
  running = $state<string | null>(null);
  /** Games the player asked to stop, including force closes after a stall. */
  stopping = $state<Record<string, boolean>>({});
  /** start_game calls that have not answered yet, by game id. */
  #starting: Record<string, Promise<void>> = {};
  /** What the latest start of a game ran instead of its main program. */
  #programs: Record<string, string | undefined> = {};
  /** The last script started from the run page. */
  script = $state<ScriptRun | null>(null);

  constructor() {
    onHostEvent<GameFinished | NativeFinished>("game_finished", (event) => this.#finished(event));
    if (inTauri && device.platform === "windows") {
      let changed = false;
      onHostEvent<string>("game_started", (id) => {
        changed = true;
        this.running = id;
      });
      onHostEvent("game_finished", () => { changed = true; });
      void call<string | null>("running_game", {}, null).then((id) => {
        if (!changed) this.running = id;
      });
    }
    onHostEvent<[string, string]>("script_output", ([id, text]) => {
      if (this.script?.gameId === id) this.script.output = text;
    });
    onHostEvent<string>("game_shown", (id) => {
      if (this.script?.gameId !== id || this.script.result) return;
      this.script.shown = true;
      nav.go({ name: "game", gameId: id });
    });
  }

  /** Runs a script of `gameId` behind the run page. */
  runScript(gameId: string, file: string): void {
    this.script = { gameId, file, output: "", shown: false };
    this.start(gameId, file).catch((error: unknown) => {
      if (this.script?.gameId === gameId) this.script.result = { error: launchError(String(error)) };
    });
  }

  /** Launches a specific executable in `gameId`'s environment without changing its main exe. */
  launchExe(gameId: string, exe: string): void {
    nav.go({ name: "launch", gameId, exe });
  }

  /** Starts `gameId` through the host. */
  start(gameId: string, exe?: string): Promise<void> {
    this.#programs[gameId] = exe;
    const request = device.nativeLaunch
      ? startNativeGame(gameId, library.get(gameId)?.exe ?? "", exe)
      : startGame(gameId, exe);
    const started = request.then(() => {
      if (this.#starting[gameId] !== started) return;
      this.running = gameId;
      pauser.reset();
    });
    this.#starting[gameId] = started;
    const settle = () => {
      if (this.#starting[gameId] === started) delete this.#starting[gameId];
    };
    started.then(settle, settle);
    return started;
  }

  /**
   * Asks the game to quit, or with `force` ends it at once. A game still
   * starting is stopped once it has started. The end arrives as game_finished.
   */
  async stop(gameId: string, force = false): Promise<void> {
    this.stopping[gameId] = true;
    const starting = this.#starting[gameId];
    if (starting) {
      // It may still be downloading what a network game needs to start.
      network.cancel();
      try {
        await starting;
      } catch {
        // It never started: nothing to stop.
        delete this.stopping[gameId];
        return;
      }
    }
    try {
      await stopGame(force);
    } catch (error) {
      // No game_finished will arrive for a stop the host could not deliver.
      this.keep(gameId);
      if (!String(error).includes(NO_GAME)) console.error("stop_game failed", error);
    }
  }

  /** The game stays after a stop request it declined; the next stop asks again. */
  keep(gameId: string): void {
    delete this.stopping[gameId];
  }

  /** The summary of the game's last run: this session's, else the library's record. */
  summaryOf(gameId: string): RunSummary | null {
    if (gameId in this.summaries) return this.summaries[gameId] ?? null;
    return library.get(gameId)?.lastSummary ?? null;
  }

  #finished(event: GameFinished | NativeFinished): void {
    const id = event.gameId;
    if (this.saveHint?.id === id) this.hint(id, null);
    delete this.#starting[id];
    if ("missingFonts" in event) saveMissingFonts(id, event.missingFonts ?? []);
    const here = nav.route.name === "game" || nav.route.name === "launch";
    const showing = here && "gameId" in nav.route && nav.route.gameId === id;
    const stopped = this.stopping[id] === true;
    delete this.stopping[id];
    if (this.pauseAfterReport === id) this.pauseAfterReport = null;
    if (this.running === id) this.running = null;
    pauser.reset();
    this.summaries[id] = event.summary;
    if (event.summary === null) {
      if (showing) nav.home();
      return;
    }
    const script = this.script?.gameId === id && !this.script.result ? this.script : null;
    if (script) {
      script.result = "error" in event
        ? { error: stopped ? t("已停止") : launchError(event.error) }
        : { exitCode: event.exitCode, entries: event.registry?.entries ?? 0 };
      const recovery = "error" in event && !stopped ? missingRuntimeComponent(event.error) : null;
      if ("error" in event && recovery && "gameId" in nav.route && nav.route.gameId === id) {
        const problem = { ...startProblem(launchError(event.error), recovery, script.file), summary: event.summary };
        if (showing) nav.replace(problemRoute(id, problem));
        else if (nav.route.name === "game-run") nav.go(problemRoute(id, problem));
        return;
      }
      // A script that never showed anything ends on the run page.
      if (!script.shown) return;
    }
    const game = library.get(id);
    if (game && !script && !game.setup && prefs.trackPlayTime) void uploadMinutes(game);
    if (game && !script && (!game.setup || "error" in event)) {
      const issue = exitProblem(event, stopped);
      if (issue) {
        const summary = event.summary;
        const archive = issue.archive && !game.setup ? captureFailure(game, summary) : undefined;
        if (!showing) return;
        const problem: LaunchProblem = {
          situation: issue.situation,
          summary,
          reason: exitReason(event, issue.situation),
          ...(this.#programs[id] ? { exe: this.#programs[id] } : {}),
          ...(archive ? { archive } : {}),
        };
        const recovery = "error" in event ? missingRuntimeComponent(event.error) : null;
        if (recovery) problem.recovery = recovery;
        else if (!archive && issue.situation === "no_start") problem.recovery = "registry";
        nav.replace(problemRoute(id, problem));
        return;
      }
    }
    if (script && "error" in event && !stopped) {
      if (showing) nav.back();
    } else if (game?.setup) {
      if (showing) nav.replace({ name: "install", gameId: id });
    } else {
      // The library decides whether to show details or a compact player.
      library.focus = { afterPlay: id };
      if (showing) nav.home();
    }
  }
}

export const runs = new Runs();

/** Localized details stay in the launcher, separate from the structured report. */
function exitReason(event: GameFinished, situation: LaunchProblem["situation"]): string {
  const { failure } = event.summary;
  if (failure?.code === "0xc0000005") return t("内存访问异常（0xc0000005）");
  if ("error" in event && event.error) return launchError(event.error);
  if (failure) return failureLabel(event.summary);
  if (situation === "no_start") return t("游戏未显示画面就退出了");
  const code = exitStatus(event);
  return code ? t("游戏意外退出（代码 {0}）", code) : t("游戏意外停止了");
}

/** Words a host launch error that names its cause for the player. */
function launchError(message: string): string {
  const component = missingRuntimeComponent(message);
  if (component?.id === "wine-mono") return t("这个程序需要 .NET 运行时（Wine Mono）");
  if (component?.id === "wine-x64") return t("这个程序需要 64 位运行环境");
  if (component) return t("需要 {0} 运行库（缺少 {1}）", component.name, component.dll ?? "");
  const missing = /^missing_dll:(.+)$/.exec(message);
  if (missing?.[1]) return t(MISSING_DLL, missing[1]);
  if (message.includes("no 4 GiB-aligned guest window")) {
    return explainJit(jit.status?.increasedMemoryLimit ? "noGuestWindowExtended" : "noGuestWindow");
  }
  return networkError(message);
}

const MISSING_DLL = "缺少 {0}：这是 Hitode 不提供的 Windows 组件。如果这个程序是启动器或正版验证程序，请改为启动游戏本体。";

/**
 * Returns true for cloud sync errors caused by broken credentials, wrong
 * passphrase, or repository tampering/mismatch rather than being offline.
 */
function isPersistentCloudSyncError(message: string): boolean {
  return /authentication|passphrase|repo\.json|repository id|encrypted repository|unencrypted repository|http 40[13]|corrupt|decrypt|secret access key|invalid remote/i.test(
    message,
  );
}

/**
 * The launch flow shared by the desktop and phone launch screens: start the
 * game through the host, then the game screen or the failure. The host does
 * not report preparation progress, so the screen shows an indeterminate bar.
 * Create it while a component initialises.
 */
export class LaunchFlow {
  view = $state<LaunchState>("prepare");
  /** Why the game stopped or cannot start. */
  reason = $state("");
  syncConflict = $state<SyncConflict | null>(null);
  syncCompat = $state<CompatMismatch | null>(null);
  /** Brief on-screen notice when a native Windows launch just pulled a synced save. */
  syncedNotice = $state<string | null>(null);
  #syncSource = $state<SyncSource | "network">("lan");
  syncError = $state("");
  recovering = $state(false);
  #gameId: () => string;
  #skipSync: () => boolean;
  #exe: () => string | undefined;
  #alive = true;
  #submitted = false;
  #cancelPause: (() => void) | null = null;
  #selectedSet: string | undefined;
  #resolved: string | null = null;

  /** The conflict is with the server that the game's files come from. */
  get networkSaves(): boolean {
    return this.#syncSource === "network";
  }

  constructor(gameId: () => string, skipSync: () => boolean, exe: () => string | undefined) {
    this.#exe = exe;
    this.#gameId = gameId;
    this.#skipSync = skipSync;
    $effect(() => {
      if (this.view !== "prepare") return;
      return nav.onBack(() => {
        this.cancel(true);
        return true;
      });
    });
    // Defer even a synchronous preflight error until the launch page is mounted.
    queueMicrotask(() => {
      if (this.#alive) void this.#start();
    });
    $effect(() => () => {
      this.#alive = false;
      this.#cancelPause?.();
    });
  }

  #pause(ms: number): Promise<void> {
    return new Promise((done) => {
      const finish = () => {
        clearTimeout(timer);
        if (this.#cancelPause === finish) this.#cancelPause = null;
        done();
      };
      const timer = setTimeout(finish, ms);
      this.#cancelPause = finish;
    });
  }

  async #start(): Promise<void> {
    const id = this.#gameId();
    this.view = "prepare";
    this.reason = "";
    this.syncConflict = null;
    this.syncCompat = null;
    this.syncedNotice = null;
    this.syncError = "";
    if (jit.active && !playback(id).tuning?.interpreter && !jitDeclined) {
      if (!jit.status) await jit.refresh();
      if (!this.#alive) return;
      if (jit.busy) {
        this.view = "jit-wait";
        await jit.settled();
        if (!this.#alive || this.view !== "jit-wait") return;
      }
      if (jit.status && !jit.status.ready && !prefs.hideJitWarnings) {
        this.view = "jit";
        return;
      }
      this.view = "prepare";
    }
    if (device.windowsNative) {
      try {
        await waitForLaunchEdits(id);
      } catch {
        this.#blocked(t("无法保存启动设置。"), "native");
        return;
      }
      if (!this.#alive || this.view !== "prepare") return;
    }
    const game = library.get(id);
    const discs = loadGameSetup(id, game?.codepage ?? 932).discs;
    const discBlocked = discs.some((disc) => androidStorage.blocked(disc, null));
    if ((game && androidStorage.blocked(game.path, game.offline)) || discBlocked) {
      this.#blocked(t("需要文件访问权限"), "permission");
      return;
    }
    if (game?.offline) {
      if (game.offline === "disk") this.#blocked(t("所在磁盘未连接"), "access");
      else this.#blocked(game.offline === "unlinked" ? t("尚未关联本机游戏文件夹") : t("找不到文件夹"), "missing");
      return;
    }
    if (!device.canLaunch) {
      this.#unsupported();
      return;
    }
    if (!inTauri) {
      // Exercise the overlay on the mock scene only in the browser dev server.
      if (import.meta.env.DEV && game) {
        // Stay on Launch about as long as a real start takes.
        await new Promise((done) => setTimeout(done, 900));
        if (this.#alive && this.view === "prepare") nav.replace({ name: "game", gameId: id });
        return;
      }
      this.#unsupported();
      return;
    }
    let hint: { source: string | null; fresh: boolean } = { source: null, fresh: false };
    this.#selectedSet = undefined;
    if (device.saveSets) try {
      const check = await checkLaunchSaves(id);
      if (!this.#alive || this.view !== "prepare") return;
      this.#selectedSet = check.kind === "ready" ? check.setId
        : check.kind === "newLaunchVariant" ? check.currentSetId : undefined;
      if (check.kind === "pendingTxBlocked") {
        this.#blocked(t("上次存档切换未完成"), "save-tx");
        return;
      }
    } catch {
      // Fall through to host start_game which enforces its own pre-launch checks.
    }
    if (device.saveSync && !this.#skipSync()) {
      let info: GameSyncInfoView | null = null;
      try {
        info = await getGameSyncInfo(id, this.#selectedSet);
      } catch {
        // Unable to inspect sync state: fall through to local launch.
      }
      if (!this.#alive || this.view !== "prepare") return;
      hint = this.#resolved !== null ? { source: this.#resolved, fresh: true } : { source: null, fresh: false };
      if (info) {
        const active = () => this.#alive && this.view === "prepare" && id === this.#gameId();
        const pass = await syncGameSources(id, info, true, active);
        if (!active() || (pass.setup && this.#needsSaveSetup(pass.setup))) return;
        if (pass.choice) {
          this.#syncSource = pass.choice.source;
          this.syncConflict = pass.choice.conflict;
          this.syncCompat = pass.choice.compat;
          this.view = "conflict";
          return;
        }
        if (pass.cloudError && isPersistentCloudSyncError(pass.cloudError)) {
          this.#blocked(t("云同步失败"), "sync-error");
          return;
        }
        // A sync pass can also capture new local progress. Discard stale provenance.
        if (pass.lan || pass.cloud || pass.lanError || pass.cloudError) {
          info = await getGameSyncInfo(id, this.#selectedSet).catch(() => info);
        }
        hint = launchSaveHint(this.#skipSync(), info ?? {}, pass, this.#selectedSet, this.#resolved);
      }
    }
    if (!this.#alive || this.view !== "prepare") return;
    if (hint.source !== null) {
      if (device.windowsNative) {
        if (hint.fresh) {
          this.syncedNotice = hint.source;
          await this.#pause(900);
          if (!this.#alive || this.view !== "prepare") return;
        }
      } else {
        runs.hint(id, hint.source);
      }
    }
    this.#submitted = true;
    runs.start(id, this.#exe()).then(
      () => {
        // The game may already have ended or been cancelled, which leaves
        // this screen or fails it.
        if (this.#alive && this.view === "prepare" && runs.running === id && !runs.stopping[id]) {
          if (device.nativeLaunch) nav.home();
          else nav.replace({ name: "game", gameId: id });
        }
      },
      (error: unknown) => {
        runs.hint(id, null);
        this.#submitted = false;
        if (!this.#alive || this.view !== "prepare") return;
        if (runs.stopping[id]) return;
        if (isCancelled(error)) {
          nav.back();
          return;
        }
        const message = String(error);
        // Builds without the command answer "Command start_game not found".
        if (message === "locale_config") this.#blocked(t("无法读取或更新 LEConfig.xml。"), "native");
        else if (/start_game.*not found/i.test(message)) this.#unsupported();
        else if (this.#needsSaveSetup(message)) return;
        else if (message === "save_tx_pending") {
          this.#blocked(t("上次存档切换未完成"), "save-tx");
        } else if (message === SAVES_CONFLICT) {
          void this.#chooseSaves(id);
        } else if (message === "launch_missing_file" || message === "launch_folder_access") {
          if (device.platform === "android" && androidStorage.supported && !androidStorage.granted) {
            this.#blocked(t("需要文件访问权限"), "permission");
          } else {
            const missing = message === "launch_missing_file";
            this.#blocked(t(missing ? "找不到游戏文件" : "无法访问游戏文件夹"), missing ? "missing" : "access");
          }
        } else if (device.nativeLaunch) this.#blocked(message, "native");
        else this.#blocked(launchError(message), missingRuntimeComponent(message) ?? "registry");
      },
    );
  }

  /** Shows the saves here and on the game's server to choose from. */
  async #chooseSaves(id: string): Promise<void> {
    const sides = await network.saveSides(id).catch(() => null);
    if (!this.#alive || this.view !== "prepare") return;
    if (!sides) {
      this.#blocked(networkError(SAVES_CONFLICT), "save-conflict");
      return;
    }
    this.#syncSource = "network";
    this.syncConflict = this.#conflictOf(sides);
    this.view = "conflict";
  }

  #conflictOf(sides: SaveSides): SyncConflict {
    return {
      kind: "localVsRemote",
      workKey: "",
      gameId: this.#gameId(),
      syncSetId: "",
      setName: sides.setName,
      local: { revId: "", updatedAt: sides.here, contentDigest: "" },
      remoteBranches: [{ revId: sides.id, deviceId: "", deviceName: sides.server, updatedAt: sides.there, contentDigest: "" }],
    };
  }

  #needsSaveSetup(error: unknown): boolean {
    if (!device.windowsNative) return false;
    const reason = saveSetupProblem(error);
    if (!reason) return false;
    this.#blocked(reason, "save-conflict");
    return true;
  }

  #blocked(reason: string, recovery: LaunchRecovery): void {
    nav.replace(problemRoute(this.#gameId(), startProblem(reason, recovery, this.#exe())));
  }

  #unsupported(): void {
    this.view = "unsupported";
    this.reason = t(UNSUPPORTED_PLATFORM);
  }

  /**
   * 取消: ends the game once it has started and goes back to its detail. It is
   * forced: a quit prompt from a game the user never saw could not be answered.
   */
  cancel(back = false): void {
    if (!this.#alive) return;
    const id = this.#gameId();
    this.#alive = false;
    this.#cancelPause?.();
    this.syncedNotice = null;
    if (this.#submitted) {
      runs.hint(id, null);
      void runs.stop(id, true);
    }
    if (back) nav.back();
    else {
      library.focus = id;
      nav.home();
    }
  }

  retry(): void {
    void this.#start();
  }

  /** Resolves a pre-launch save sync conflict, then launches. */
  async resolveSyncConflict(resolution: ConflictResolution): Promise<void> {
    if (!this.syncConflict || this.recovering) return;
    this.recovering = true;
    this.syncError = "";
    try {
      if (this.#syncSource === "network") {
        const shown = this.syncConflict.remoteBranches[0]?.revId ?? "";
        await network.resolveSaves(this.#gameId(), shown, resolution.choice === "keepLocal");
      } else if (this.#syncSource === "cloud") {
        const result = await resolveSyncConflictCloudApi(this.#gameId(), this.syncConflict, resolution);
        await cloudSync.afterChoice(this.#gameId(), result);
      } else {
        await resolveSyncConflictApi(this.#gameId(), this.syncConflict, resolution);
      }
      if (this.#syncSource === "network" || this.syncConflict.localSetId === this.#selectedSet) {
        this.#resolved = remoteChoice(this.syncConflict, resolution);
      }
      if (this.#alive) this.retry();
    } catch (error) {
      if (this.#alive) await this.#choiceFailed(String(error));
    } finally {
      this.recovering = false;
    }
  }

  async #choiceFailed(error: string): Promise<void> {
    if (error === "save_tx_pending") {
      this.#blocked(t("上次存档切换未完成"), "save-tx");
    } else if (error === SAVES_CONFLICT) {
      // Either side has saved again since it was shown.
      const sides = await network.saveSides(this.#gameId()).catch(() => null);
      if (!this.#alive || !sides) return;
      this.syncConflict = this.#conflictOf(sides);
      this.syncError = t("存档又有更改，请重新选择。");
    } else {
      this.syncError = networkError(error);
    }
  }

  /** Resolves a pre-launch save compatibility mismatch, then launches. */
  async resolveSyncCompat(resolution: CompatResolution): Promise<void> {
    if (!this.syncCompat || this.recovering) return;
    this.recovering = true;
    this.syncError = "";
    try {
      const id = this.#gameId();
      let result: SetSyncOutcome;
      if (this.#syncSource === "cloud") {
        const cloud = await resolveSyncCompatCloudApi(id, this.syncCompat, resolution);
        await cloudSync.afterChoice(id, cloud);
        result = cloud;
      } else {
        result = await resolveSyncCompatApi(id, this.syncCompat, resolution);
      }
      if ((result.action === "pulled" && result.materialized || result.action === "createdLocalSet")
          && result.localSetId === this.#selectedSet) this.#resolved = result.fromDeviceName;
      if (this.#alive) this.retry();
    } catch (error) {
      if (this.#alive) this.syncError = String(error);
    } finally {
      this.recovering = false;
    }
  }

  /** Enables JIT from the recommendation, then starts the game once it is ready. */
  async enableJit(): Promise<void> {
    this.view = "jit-wait";
    await jit.enable();
    await jit.settled();
    if (this.#alive && this.view === "jit-wait") void this.#start();
  }

  /** 仍然开始: plays interpreted, without asking again this session. */
  withoutJit(): void {
    jitDeclined = true;
    void this.#start();
  }

  /** 更换主程序: the game's settings, in place of the launch screen. */
  changeExe(): void {
    nav.replace({ name: "game-settings", gameId: this.#gameId() });
  }
}
