import { loadGameSetup, saveGameSetup } from "./fake-settings";
import type { Codepage } from "./host";
import { library } from "./library.svelte";
import { on } from "svelte/events";
import { call } from "./bridge";
import { device } from "./device.svelte";
import { t } from "./i18n.svelte";
import { persistLocale, queueLaunchEdit, sharedLocale, validGuid, type LocaleProfile } from "./locale-profiles";
import { notice } from "./notice.svelte";
import { windowsTools, type ToolAction, type ToolSettings } from "./windows-tools";

// A write invalidates other mounted views, including the card behind game settings.
let revision = $state(0);
let launchRevision = $state(0);

export function bumpNativeLaunch() {
  launchRevision++;
}

export function nativeLaunchVersion() {
  return launchRevision;
}

export class WindowsToolsState {
  #view = $state.raw<{ id: string | undefined; settings: ToolSettings }>();
  profiles = $state.raw<LocaleProfile[]>([]);
  get settings() {
    const view = this.#view;
    return view && view.id === this.id() ? view.settings : undefined;
  }
  error = $state("");
  #pending = $state(0);
  get busy() { return this.#pending > 0; }

  get canSetEncoding() {
    return !device.windowsNative || !!this.settings?.paths.localeEmulator;
  }

  async chooseLocale() {
    try {
      await this.run({ kind: "choose", tool: "localeEmulator" });
    } catch (reason) {
      notice.error = reason === "locale_config" ? t("无法读取或更新 LEConfig.xml。")
        : reason === "invalid_tool" ? t("请选择已安装的 {0}。", "LEProc.exe")
        : t("无法读取设置或启动工具，请检查本机路径。");
    }
  }

  constructor(private id: () => string | undefined = () => undefined) {
    $effect(() => {
      const gameId = id();
      const requested = revision;
      if (!device.windowsNative) {
        this.#view = undefined;
        return;
      }
      let active = true;
      void windowsTools({ kind: "list" }, gameId).then(view => {
        if (active && requested === revision) this.#view = { id: gameId, settings: view };
      }).catch(() => {
        if (active) this.error = t("无法读取设置或启动工具，请检查本机路径。");
      });
      return () => { active = false; };
    });

    $effect(() => {
      const exe = this.settings?.paths.localeEmulator;
      if (!device.windowsNative || !exe) {
        this.profiles = [];
        return;
      }
      let request = 0;
      const refresh = async () => {
        const current = ++request;
        try {
          const list = await call<LocaleProfile[]>("windows_locale_profiles", { exe }, []);
          if (current === request) {
            this.profiles = list;
            this.error = "";
          }
        } catch (reason) {
          if (current !== request) return;
          this.profiles = [];
          if (reason === "invalid_tool") revision++;
          else this.error = t("无法读取或更新 LEConfig.xml。");
        }
      };
      void refresh();
      const stop = on(window, "focus", refresh);
      return () => { request++; stop(); };
    });
  }

  run(action: ToolAction, id = this.id()) {
    return queueLaunchEdit(id ?? "", () => this.#execute(action, id));
  }

  async setLocale(id: string, exe: string, page: number, guid: string, off: boolean, codepage?: Codepage) {
    try {
      await queueLaunchEdit(id, async () => {
        const previous = (await windowsTools({ kind: "list" }, id)).overrides.localeEmulator ?? null;
        const oldPage = (library.get(id)?.codepage ?? page) as Codepage;
        await persistLocale(off ? false : validGuid(guid) ? true : null, previous, codepage, oldPage,
          enabled => this.#execute({ kind: "setLaunch", tool: "localeEmulator", enabled }, id),
          value => library.setRun(id, { codepage: value }),
          () => {
            const setup = loadGameSetup(id, page);
            (setup.nativeLaunch ??= {})[exe] = sharedLocale(setup.nativeLaunch[exe], guid);
            saveGameSetup(id, setup);
            bumpNativeLaunch();
          });
      });
    } catch {
      notice.error = t("无法保存启动设置。");
    }
  }

  async #execute(action: ToolAction, id: string | undefined) {
    this.#pending++;
    this.error = "";
    try {
      // File choices are global. Only a game-scoped view includes its overrides.
      const scope = action.kind === "choose" ? undefined : id;
      const view = await windowsTools(action, scope);
      if (this.id() === id) {
        const settings = scope === id ? view : { ...view, overrides: this.settings?.overrides ?? {} };
        this.#view = { id, settings };
      }
      if (action.kind !== "start" && action.kind !== "list") revision++;
    } finally {
      this.#pending--;
    }
  }
}
