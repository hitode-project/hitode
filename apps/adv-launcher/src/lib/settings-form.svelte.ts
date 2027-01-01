import { queueLaunchEdit } from "./locale-profiles";
import { nativeLaunchVersion, WindowsToolsState } from "./windows-tools.svelte";
import { device } from "./device.svelte";
import { acceptsProgram } from "./bridge";
import { t } from "./i18n.svelte";
import {
  GAME_DEFAULTS,
  gameOverrides,
  codepagePreview,
  fakeRegistryFiles,
  fakeRoots,
  loadGameSetup,
  loadMissingFonts,
  saveGameSetup,
  type GameSetup,
  type GameValues,
  type LibraryRoot,
  type OverrideKey,
  fakeArch,
} from "./fake-settings";
import { call, inTauri } from "./bridge";
import { missingFonts, type FontFile, type FontSlot, type MissingFont } from "./font-setup";
import { libraryInspect, type Codepage, type ExeCandidate } from "./host";
import { library } from "./library.svelte";
import { playtimeTracking } from "./play-sync.svelte";
import { prefs, savePrefs, type Accent, type Filter, type Prefs } from "./prefs.svelte";
import { filterOverride, gameFilter, setGameFilter } from "./upscaling.svelte";
import type { Game } from "./types";

// State shared by the desktop and phone settings screens.

export function setPref<K extends keyof Prefs>(key: K, value: Prefs[K]): void {
  prefs[key] = value;
  // Changing a switch answers the guide's question too.
  if (key === "fetchVndb") prefs.vndbAsked = true;
  if (key === "fetchVndb" || key === "fetchNextmoe" || key === "fetchBangumi") prefs.sourcesAsked = true;
  if (key === "sourceOrder") library.applySourceOrder();
  savePrefs();
}

export function retryTracking() {
  const target = playtimeTracking.failedTarget;
  if (target === undefined) return;
  setPref("trackPlayTime", target);
  playtimeTracking.retry++;
}

export const ACCENTS: { value: Accent; label: string }[] = [
  { value: "blue", label: "蓝" },
  { value: "sky", label: "天蓝" },
  { value: "teal", label: "青绿" },
  { value: "green", label: "绿" },
  { value: "amber", label: "琥珀" },
  { value: "pink", label: "粉" },
  { value: "violet", label: "紫" },
  { value: "graphite", label: "石墨" },
];

/** Library folders kept for the session. */
class GeneralSettings {
  roots = $state<LibraryRoot[]>(fakeRoots.map((r) => ({ ...r })));
  keyReset = $state(false);

  rootMeta(root: LibraryRoot): string {
    const count = library.games.filter((g) => g.path.startsWith(root.path + "/")).length;
    return root.depth === null ? t("磁盘未连接 · {0} 个游戏", count) : t("自动发现 · {0} 层 · {1} 个游戏", root.depth, count);
  }

  removeRoot(id: string): void {
    this.roots = this.roots.filter((r) => r.id !== id);
  }
}

export const general = new GeneralSettings();

type FontKey = FontSlot;

/** What `game_fonts` reports: the imported files' current families and the game's own files. */
interface GameFonts {
  imported: FontFile[];
  shipped: FontFile[];
}

/**
 * One game's settings form: run setup and per-game overrides of global values.
 * Create it during component setup; edits are persisted as they happen.
 */
export class GameForm {
  readonly #initial: Game;
  readonly toolState: WindowsToolsState;
  setup: GameSetup;
  /** The folder's selectable programs in Tauri; read once when the form opens. */
  #candidates = $state<ExeCandidate[]>([]);
  /** Top-level `.bat`/`.cmd`/`.reg` files discovered in the game folder. */
  #scripts = $state<string[]>([]);
  /** The host's families and those of drive C:'s Fonts folder, offered in the font menus. */
  systemFonts = $state<string[]>([]);
  /** Font files the game ships, relative to its program; each start installs them. */
  shippedFonts = $state<FontFile[]>([]);

  /** Imported files that are gone or no longer hold a font. */
  unavailableFonts = $state<string[]>([]);
  /** Families the last run asked for that nothing installed provided. */
  readonly #missing: string[];
  error = $state("");

  static readonly LETTERS = ["D:", "E:", "F:", "G:"];
  static readonly FONTS: { key: FontKey; name: string; lang: string; preview: string }[] = [
    { key: "gothic", name: "ＭＳ ゴシック", lang: "ja", preview: "「……また、夏が来るね」" },
    { key: "mincho", name: "ＭＳ 明朝", lang: "ja", preview: "「……また、夏が来るね」" },
    { key: "chinese", get name() { return t("中文字体"); }, lang: "zh-CN", preview: "「……夏天又要来了」" },
  ];

  /** Global values the per-game settings fall back to. */
  readonly global = $derived<GameValues>({
    scale: prefs.scale,
    filter: prefs.filter,
    dedither: prefs.dedither,
    displayProfile: prefs.displayProfile,
    ff: prefs.fastForward,
    ...GAME_DEFAULTS,
  });
  /** Advanced settings this game changes on its own page. */
  get advancedCount(): number {
    return Object.keys(this.setup.tuning ?? {}).length + Object.keys(this.setup.system ?? {}).length;
  }
  readonly anyOverridden = $derived(
    this.advancedCount > 0 || (Object.keys(this.global) as OverrideKey[]).some((k) => this.overridden(k)),
  );
  /** The game's title as it reads with the current code page. */
  readonly encPreview: string;
  /** The imported files still found, whose families a run has. */
  readonly #foundFiles = $derived.by(() => this.setup.fontFiles.filter((f) => !this.unavailableFonts.includes(f.path)));
  /** Families for the font menus: imported, then shipped, then the host's. */
  readonly fontGroups = $derived.by(() => {
    const imported = this.#foundFiles.flatMap((f) => f.families);
    const shipped = this.shippedFonts.flatMap((f) => f.families);
    const listed = new Set([...imported, ...shipped, ...this.systemFonts]);
    // A choice whose file was removed stays listed with the imported ones.
    const chosen = [
      ...GameForm.FONTS.map((f) => this.value(f.key)).filter((v) => v.startsWith("font:")).map((v) => v.slice(5)),
      ...Object.values(this.setup.fontMap ?? {}),
    ];
    const seen = new Set<string>();
    const unique = (names: string[]) => names.filter((name) => !seen.has(name) && !!seen.add(name));
    return [
      { label: t("已导入"), names: unique([...imported, ...chosen.filter((name) => !listed.has(name))]) },
      { label: t("游戏自带"), names: unique(shipped) },
      { label: t("系统字体"), names: unique(this.systemFonts) },
    ].filter((group) => group.names.length > 0);
  });
  /** Families to replace: those the last run lacked, then those already replaced. */
  readonly missingFonts: MissingFont[];
  readonly smoothClass = $derived(this.value("smooth") === "on" ? "sm-on" : this.value("smooth") === "off" ? "sm-off" : "");

  /** Main program choices; in Tauri the current one stays listed even if it is gone. */
  readonly exes: string[];
  readonly exe: string;
  /** Short hint summarizing extra runnable tools, scripts or registry files in the folder. */
  readonly otherRunHint: string;

  constructor(game: Game) {
    this.#initial = game;
    this.#missing = loadMissingFonts(game.id);
    this.setup = $state(loadGameSetup(game.id, game.codepage));
    this.missingFonts = $derived(missingFonts(this.#missing, this.setup.fontMap ?? {}, this.#foundFiles));
    this.encPreview = $derived(codepagePreview(this.game.title, this.setup.nativeCodepage, this.game.codepage));
    this.exes = $derived.by(() => {
      if (!inTauri) return this.setup.exes;
      const paths = this.#candidates.map((e) => e.path);
      const current = this.game.exe.toLowerCase();
      return paths.some((p) => p.toLowerCase() === current) ? paths : [this.game.exe, ...paths];
    });
    this.exe = $derived(inTauri ? this.game.exe : this.setup.exe);
    this.otherRunHint = $derived.by(() => {
      const main = this.exe.toLowerCase();
      const extraExes = this.exes.filter((name) => name.toLowerCase() !== main);
      const all = [...this.#scripts, ...extraExes];
      if (all.length === 0) return "";
      return all.length === 1 ? all[0]! : t("{0} 等 {1} 项", all[0]!, all.length);
    });
    this.toolState = new WindowsToolsState(() => this.game.setup ? undefined : this.game.id);
    $effect(() => {
      if (!device.windowsNative) return;
      nativeLaunchVersion();
      this.setup.nativeLaunch = loadGameSetup(game.id, game.codepage).nativeLaunch ?? {};
    });
    $effect(() => {
      saveGameSetup(game.id, $state.snapshot(this.setup));
    });
    $effect(() => {
      const incoming = gameOverrides(game.id);
      if (JSON.stringify(incoming) !== JSON.stringify(this.setup.overrides)) {
        this.setup.overrides = structuredClone(incoming);
      }
    });
    if (inTauri) {
      void this.#inspect();
      void Promise.all([
        !device.embedded ? [] : call<FontFile[]>("drive_fonts", {}, []),
        call<string[]>("font_families", { path: null }, []),
      ]).then(([drive, host]) => this.systemFonts = [...drive.flatMap((f) => f.families), ...host].sort())
        .catch((e) => this.error = String(e));
      void this.#readFonts();
    } else {
      this.#scripts = [...(fakeRegistryFiles[game.id] ?? [])];
    }
  }

  /** The library's current entry; host updates replace it. */
  get game(): Game {
    return library.get(this.#initial.id) ?? this.#initial;
  }

  /** The width of a listed program; none for one that is gone. */
  archOf(exe: string): ExeCandidate["arch"] | undefined {
    if (!inTauri) return fakeArch(exe);
    return this.#candidates.find((e) => e.path.toLowerCase() === exe.toLowerCase())?.arch;
  }

  async #inspect(): Promise<void> {
    try {
      const found = await libraryInspect(this.game.path);
      this.#candidates = found?.exes.filter((e) => acceptsProgram(e.arch, device.windowsNative)) ?? [];
      this.#scripts = found?.registryFiles ?? [];
    } catch (error) {
      console.error("library_inspect failed", error);
    }
  }

  /** Refreshes the imported files' families and lists the game's own font files. */
  async #readFonts(): Promise<void> {
    try {
      const paths = this.setup.fontFiles.map((f) => f.path);
      const found = !device.embedded
        ? { imported: await Promise.all(paths.map((path) =>
            call<FontFile>("read_font_file", { path }, { path, families: [], aliases: [] }))), shipped: [] }
        : await call<GameFonts>("game_fonts", { id: this.game.id, imported: paths }, { imported: [], shipped: [] });
      this.shippedFonts = found.shipped;
      this.unavailableFonts = found.imported.filter((f) => f.families.length === 0).map((f) => f.path);
      for (const file of found.imported) {
        const kept = this.setup.fontFiles.find((f) => f.path === file.path);
        if (kept && file.families.length > 0) Object.assign(kept, file);
      }
    } catch (error) {
      console.error("game_fonts failed", error);
    }
  }

  /** Runs another program of the folder, with the code page detected for it. */
  setExe(exe: string): void {
    if (!inTauri) {
      this.setup.exe = exe;
      return;
    }
    const codepage = this.#candidates.find((e) => e.path === exe)?.codepage;
    const id = this.game.id;
    void queueLaunchEdit(id, () => library.setRun(id, codepage ? { exe, codepage } : { exe }))
      .catch(() => this.error = t("无法保存启动设置。"));
  }

  get workingDirectory() {
    return this.setup.nativeLaunch?.[this.exe]?.workingDirectory;
  }

  setWorkingDirectory(value: string) {
    if (value === "") delete this.setup.nativeLaunch?.[this.exe]?.workingDirectory;
    else ((this.setup.nativeLaunch ??= {})[this.exe] ??= {}).workingDirectory = value;
  }

  get launchArguments(): string {
    return this.setup.launchArguments?.[this.exe] ?? "";
  }

  setLaunchArguments(value: string): void {
    if (value === "") delete this.setup.launchArguments?.[this.exe];
    else (this.setup.launchArguments ??= {})[this.exe] = value;
  }

  get localeProfile(): string {
    return this.setup.nativeLaunch?.[this.exe]?.localeProfile ?? "";
  }

  localeEdit = $state(0);

  setLocaleProfile(guid: string, off = false, codepage?: Codepage) {
    return this.toolState.setLocale(this.game.id, this.exe, this.game.codepage, guid, off, codepage);
  }

  setCodepage(codepage: Codepage): void {
    if (device.windowsNative && !this.game.setup) {
      this.localeEdit++;
      void this.setLocaleProfile("", false, codepage);
    } else {
      const id = this.game.id;
      void queueLaunchEdit(id, () => library.setRun(id, { codepage }))
        .catch(() => this.error = t("无法保存启动设置。"));
    }
  }

  value<K extends OverrideKey>(key: K): GameValues[K] {
    if (key === "filter") return gameFilter(this.game.id) as GameValues[K];
    return this.setup.overrides[key] ?? this.global[key];
  }

  overridden(key: OverrideKey): boolean {
    if (key === "filter") return filterOverride(this.game.id) !== undefined;
    if (key === "dedither" || key === "displayProfile") return this.setup.overrides[key] !== undefined;
    return this.value(key) !== this.global[key];
  }

  pick<K extends OverrideKey>(key: K, v: GameValues[K]): void {
    if (key === "filter") {
      setGameFilter(this.game.id, v as Filter);
      return;
    }
    if (key !== "dedither" && key !== "displayProfile" && v === this.global[key]) delete this.setup.overrides[key];
    else this.setup.overrides[key] = v;
  }

  reset(key: OverrideKey): void {
    if (key === "filter") {
      setGameFilter(this.game.id, "inherit");
      return;
    }
    if (key === "scale") {
      delete this.setup.overrides.customAspect;
      delete this.setup.overrides.customZoom;
    }
    delete this.setup.overrides[key];
  }

  resetAll(): void {
    this.setup.overrides = {};
    delete this.setup.tuning;
    delete this.setup.system;
    setGameFilter(this.game.id, "inherit");
  }

  get discsFull(): boolean {
    return false;
  }

  async addDisc(): Promise<void> {
    this.error = "";
    try {
      const path = await call<string | null>("pick_game_file", { kind: "disc" }, null);
      if (path && !this.setup.discs.includes(path)) this.setup.discs.push(path);
    } catch (e) { this.error = String(e); }
  }

  removeDisc(index: number): void {
    this.setup.discs.splice(index, 1);
  }

  /** Installs a font file for this game; the menus then offer its families. */
  async importFont(): Promise<void> {
    this.error = "";
    try {
      const path = await call<string | null>("pick_game_file", { kind: "font" }, null);
      if (!path) return;
      const file = await call<FontFile>("read_font_file", { path }, { path, families: [], aliases: [] });
      if (file.families.length === 0) throw new Error(t("字体文件没有可用的字形面"));
      const kept = this.setup.fontFiles.find((f) => f.path === path);
      if (kept) Object.assign(kept, file);
      else this.setup.fontFiles.push(file);
      this.unavailableFonts = this.unavailableFonts.filter((p) => p !== path);
    } catch (e) { this.error = String(e); }
  }

  removeFont(path: string): void {
    this.setup.fontFiles = this.setup.fontFiles.filter((f) => f.path !== path);
  }

  /** Replaces `family` in every font call of the game with a menu choice: `font:<family>`, or `auto` for none. */
  replaceFont(family: string, choice: string): void {
    const map = (this.setup.fontMap ??= {});
    for (const known of Object.keys(map)) {
      if (known.toLowerCase() === family.toLowerCase()) delete map[known];
    }
    if (choice.startsWith("font:")) map[family] = choice.slice(5);
  }

  /** CSS font stack previewing a font choice. */
  static fontFamily(choice: string, language = "ja"): string {
    const fallback = language === "ja" ? "var(--font-ja)" : "var(--font-ui)";
    if (choice === "serif") return "var(--font-serif-ja)";
    if (choice.startsWith("font:")) return `"${choice.slice(5)}", ${fallback}`;
    return fallback;
  }
}
