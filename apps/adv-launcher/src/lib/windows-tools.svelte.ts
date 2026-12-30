import { on } from "svelte/events";
import { call, inTauri } from "./bridge";
import { device } from "./device.svelte";
import { gameNativeLaunch, loadGameSetup, saveGameSetup } from "./fake-settings";
import { libraryInspect, type Codepage } from "./host";
import { t } from "./i18n.svelte";
import { library } from "./library.svelte";
import { chooseProfile, localeEnabled, profileForCodepage, selectedProfile, supportsLocale, type LocaleProfile } from "./locale-profiles";
import type { Game } from "./types";
import { windowsTools, type ToolAction, type ToolSettings } from "./windows-tools";

// A write invalidates other mounted views, including the menu over an open card.
let revision = $state(0);

export class WindowsToolsState {
  #view = $state.raw<{ id: string | undefined; settings: ToolSettings }>();
  get settings() {
    const view = this.#view;
    return view && view.id === this.id() ? view.settings : undefined;
  }
  profiles = $state.raw<LocaleProfile[]>([]);
  error = $state("");
  busy = $state(false);
  readonly path: string | undefined;

  constructor(private id: () => string | null | undefined = () => undefined, override?: () => string | undefined) {
    this.path = $derived(override?.() || this.settings?.paths.localeEmulator);
    $effect(() => {
      const gameId = id();
      void revision;
      if (!device.windowsNative || gameId === null) {
        this.#view = undefined;
        return;
      }
      let active = true;
      void windowsTools({ kind: "list" }, gameId).then(view => {
        if (active) this.#view = { id: gameId, settings: view };
      }).catch(() => {
        if (active) this.error = t("无法读取设置或启动工具，请检查本机路径。");
      });
      return () => { active = false; };
    });
    $effect(() => {
      const exe = this.path;
      this.profiles = [];
      if (!device.windowsNative || !exe) return;
      // LEConfig.xml can change in the external editor while Hitode is open.
      let request = 0;
      const refresh = async () => {
        const current = ++request;
        const list = await call<LocaleProfile[]>("windows_locale_profiles", { exe }, []).catch(() => []);
        if (current === request) this.profiles = list;
      };
      void refresh();
      const stop = on(window, "focus", refresh);
      return () => { request++; stop(); };
    });
  }

  async run(action: ToolAction) {
    const id = this.id();
    if (id === null || this.busy) return;
    this.busy = true;
    this.error = "";
    try {
      const view = await windowsTools(action, id);
      if (this.id() === id) this.#view = { id, settings: view };
      if (action.kind !== "start" && action.kind !== "list") revision++;
    } finally {
      this.busy = false;
    }
  }
}

export class GameLocale {
  readonly tools: WindowsToolsState;
  readonly options;
  readonly supported: boolean;
  readonly enabled: boolean;
  readonly guid: string;
  readonly profile: LocaleProfile | undefined;
  #inspected = $state.raw<{ folder: string; exe: string }>();
  #saving = $state(false);

  get saving() {
    return this.tools.busy || this.#saving;
  }

  constructor(private game: () => Game, supported?: () => boolean) {
    const id = $derived.by(() => {
      const g = game();
      return device.windowsNative && !g.setup && !g.archived && (supported || !g.offline) ? g.id : null;
    });
    this.options = $derived(gameNativeLaunch(game().id)?.[game().exe]);
    this.tools = new WindowsToolsState(() => id, () => id ? this.options?.localeEmulator : undefined);
    this.guid = $derived(this.options?.localeProfile ?? "");
    this.profile = $derived(selectedProfile(this.tools.profiles, this.guid));
    this.supported = $derived(!!id && !game().offline && (supported ? supported()
      : this.#inspected?.folder === game().path && this.#inspected.exe === game().exe));
    this.enabled = $derived(this.supported && !!this.tools.path && !!this.tools.settings
      && localeEnabled(this.tools.settings, !!(this.options?.localeEmulator || this.options?.useGlobalLocale)));

    // Settings already inspected the folder for its main program picker.
    if (!supported) {
      const folder = $derived(id && this.tools.path ? game().path : null);
      const exe = $derived(game().exe);
      $effect(() => {
        this.#inspected = undefined;
        if (!folder) return;
        const main = { folder, exe };
        let active = true;
        void libraryInspect(folder).then(found => {
          if (active && found && supportsLocale(found.exes, main.exe)) this.#inspected = main;
        }).catch(() => { /* Unknown architectures must launch directly. */ });
        return () => { active = false; };
      });
    }
  }

  nativeOption(key: "workingDirectory" | "localeEmulator" | "localeProfile", value: string, game = this.game()) {
    const { id, exe, codepage } = game;
    const setup = loadGameSetup(id, codepage);
    const options = ((setup.nativeLaunch ??= {})[exe] ??= {});
    if (value) options[key] = value;
    else delete options[key];
    if (key === "localeEmulator") {
      delete options.localeProfile;
      delete options.useGlobalLocale;
    }
    saveGameSetup(id, setup);
  }

  async toggle(enabled: boolean) {
    const { id, exe, codepage } = this.game();
    await this.tools.run({ kind: "setLaunch", tool: "localeEmulator", enabled });
    // Older clients resolved the shared path before the host saw the per-game rule.
    const setup = loadGameSetup(id, codepage);
    const options = setup.nativeLaunch?.[exe];
    if (options?.useGlobalLocale) {
      delete options.useGlobalLocale;
      saveGameSetup(id, setup);
    }
  }

  async select(value: string) {
    if (this.saving || !this.supported) return;
    this.#saving = true;
    const game = this.game();
    const profiles = this.tools.profiles;
    try {
      await this.toggle(value !== "off");
      if (value !== "off") {
        await chooseProfile(profiles, value, guid => this.nativeOption("localeProfile", guid, game),
          cp => this.#saveCodepage(game, cp));
      }
    } catch {
      if (this.game().id === game.id) this.tools.error = t("无法保存转区设置，请重试。");
    } finally {
      this.#saving = false;
    }
  }

  async setCodepage(codepage: Codepage) {
    const game = this.game();
    const match = profileForCodepage(this.tools.profiles, this.guid, this.enabled, codepage);
    if (match && match !== this.profile) this.nativeOption("localeProfile", match.guid);
    await this.#saveCodepage(game, codepage);
  }

  async #saveCodepage(game: Game, codepage: Codepage) {
    if (game.codepage === codepage) return;
    if (!inTauri) {
      game.codepage = codepage;
      return;
    }
    await library.setRun(game.id, { codepage });
    if (this.game().id === game.id && library.get(game.id)?.codepage !== codepage) {
      this.tools.error = t("无法保存编码，请重试。");
    }
  }
}
