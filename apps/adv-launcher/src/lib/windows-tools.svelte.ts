import { on } from "svelte/events";
import { call } from "./bridge";
import { device } from "./device.svelte";
import { t } from "./i18n.svelte";
import type { LocaleProfile } from "./locale-profiles";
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
  busy = $state(false);

  get canSetEncoding() {
    return !device.windowsNative || !!this.settings?.paths.localeEmulator;
  }

  async chooseLocale() {
    try {
      await this.run({ kind: "choose", tool: "localeEmulator" });
    } catch (reason) {
      notice.error = reason === "invalid_tool" ? t("请选择已安装的 {0}。", "LEProc.exe")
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
    if (this.busy) return;
    this.busy = true;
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
      this.busy = false;
    }
  }
}
