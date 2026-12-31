<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import LocalePicker from "./LocalePicker.svelte";
  import { tick } from "svelte";
  import { launchLabel, toolIds, tools, type ToolAction } from "../lib/windows-tools";
  import SelectFace from "./SelectFace.svelte";
  import { expand } from "../lib/transitions";
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { call } from "../lib/bridge";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  const id = $props.id();
  let error = $state("");

  const locale = $derived(form.locale);
  const settings = $derived(locale.tools.settings);
  const saving = $derived(locale.saving);
  const shared = $derived(settings?.paths.localeEmulator);
  const emulated = $derived(locale.enabled);
  const configured = $derived(toolIds.filter(tool => tool !== "localeEmulator" && settings?.paths[tool]));

  async function configure(action: Extract<ToolAction, { kind: "setLaunch" }>) {
    error = "";
    try {
      if (action.tool === "localeEmulator") await locale.toggle(!!action.enabled);
      else await locale.tools.run(action);
    } catch {
      error = t("无法读取设置或启动工具，请检查本机路径。");
    }
  }

  let custom = $state(false);
  let guidInput = $state<HTMLInputElement>();
  const showGuid = $derived(custom || (!!locale.guid && !locale.profile));

  $effect(() => {
    void form.exe;
    void locale.tools.path;
    custom = false;
  });

  async function editGuid(enabled: boolean) {
    custom = enabled;
    if (enabled) {
      await tick();
      guidInput?.select();
    }
  }

  let shortcut = $state("");
  let creating = $state(false);
  async function createShortcut() {
    if (creating) return;
    creating = true;
    error = shortcut = "";
    try {
      const name = await call<string>("windows_create_shortcut", { id: form.game.id }, "");
      if (!name) throw new Error();
      shortcut = t("已在桌面创建 {0}", name);
    } catch {
      error = t("无法创建快捷方式，请检查主程序和桌面写入权限。");
    } finally {
      creating = false;
    }
  }

  let copied = $state("");
  async function copyCommand() {
    error = "";
    const exe = form.exe;
    try {
      const command = await call<string>("windows_launch_command", { id: form.game.id }, "");
      if (!command) throw new Error();
      await navigator.clipboard.writeText(command);
      copied = exe;
      setTimeout(() => (copied = ""), 2200);
    } catch {
      error = t("无法复制启动命令。");
    }
  }

  async function useShared() {
    await configure({ kind: "setLaunch", tool: "localeEmulator", enabled: true });
    if (!error) form.nativeOption("localeEmulator", "");
  }

  async function chooseLauncher() {
    error = "";
    try {
      const exe = await call<string | null>("pick_game_file", { kind: "locale_emulator" }, null);
      if (!exe) return;
      if (!/[\\/]LEProc\.exe$/i.test(exe)) {
        error = t("请选择 LEProc.exe");
        return;
      }
      form.nativeOption("localeEmulator", exe);
      await configure({ kind: "setLaunch", tool: "localeEmulator", enabled: true });
    } catch (e) {
      error = String(e);
    }
  }
</script>

<details>
  <summary {id}>
    {t("启动参数")}
    <span aria-hidden="true"><Icon name="chevron-down" size={12} stroke={1.6} /></span>
  </summary>
  <div class="arguments">
    <div class="field input-wrap">
      <input type="text" dir="ltr" value={form.launchArguments}
        aria-labelledby={id} aria-describedby={`${id}-hint`}
        placeholder={t("留空使用默认方式")}
        autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
        oninput={(event) => form.setLaunchArguments(event.currentTarget.value)} />
    </div>
    <p id={`${id}-hint`}>{t("下次启动此主程序时生效。")}</p>
  </div>
</details>
{#if device.nativeLaunch}
  <div class="row">
    <label for={id + "-cwd"}>{t("工作目录")}</label>
    <span class="field input-wrap">
      <input id={id + "-cwd"} dir="ltr" disabled={emulated}
        value={displayWinPath(form.nativeOptions?.workingDirectory)} placeholder={t("游戏目录")}
        autocomplete="off" spellcheck={false}
        oninput={e => form.nativeOption("workingDirectory", e.currentTarget.value)} />
    </span>
  </div>
  {#if device.windowsNative}
    {#if locale.supported}
      <div class="row compact">
        <span>Locale Emulator</span>
        <div class="locale">
          <LocalePicker {locale} {custom} oncustom={editGuid} />
        </div>
        {#if emulated}
          <button class="quiet" disabled={saving} onclick={chooseLauncher}
            aria-label={t("为此游戏选择 LEProc.exe…")} title={displayWinPath(locale.tools.path)}>
            <Icon name="folder" size={15} />
          </button>
          {#if form.nativeOptions?.localeEmulator && shared}
            <button class="quiet" disabled={saving} onclick={useShared}
              aria-label={t("使用全局转区工具")} title={displayWinPath(shared)}>{t("跟随全局")}</button>
          {/if}
        {/if}
      </div>
      {#if emulated && showGuid}
        <div class="row" transition:expand>
          <label for={id + "-profile"}>{t("转区配置 GUID")}</label>
          <span class="field input-wrap">
            <input bind:this={guidInput} id={id + "-profile"} dir="ltr" value={form.nativeOptions?.localeProfile ?? ""}
              placeholder={t("留空使用默认方式")} autocomplete="off" spellcheck={false}
              oninput={e => form.nativeOption("localeProfile", e.currentTarget.value.trim())} />
          </span>
        </div>
      {/if}
    {/if}
    {#if configured.length}
      <div class="row compact">
        <span>{t("随游戏启动")}</span>
        {#each configured as tool (tool)}
          {@const current = settings?.overrides[tool]}
          <label class="companion">
            {tools[tool].name}
            <SelectFace>
              <select disabled={saving} aria-label={launchLabel(tool)}
                value={current == null ? "inherit" : current ? "on" : "off"}
                onchange={event => {
                  const value = event.currentTarget.value;
                  void configure({ kind: "setLaunch", tool, enabled: value === "inherit" ? null : value === "on" });
                }}>
                <option value="inherit">{t("跟随全局（{0}）", settings?.defaults[tool] ? t("开") : t("关"))}</option>
                <option value="on">{t("开")}</option>
                <option value="off">{t("关")}</option>
              </select>
            </SelectFace>
          </label>
        {/each}
      </div>
    {/if}
  {/if}
  <div class="row">
    <span>{t("启动命令")}</span>
    <button class="quiet" onclick={copyCommand}>{t(copied === form.exe ? "已复制" : "复制启动命令")}</button>
    {#if device.windowsNative}
      <button class="quiet" disabled={creating} onclick={createShortcut}>{t("创建桌面快捷方式")}</button>
    {/if}
  </div>
  {#if shortcut}<p role="status">{shortcut}</p>{/if}
  {#if error}<p role="alert">{error}</p>{/if}
{/if}

<style>
  [role="status"] { overflow-wrap: anywhere; color: var(--fg2); }
  .row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--form-gap);
    min-height: var(--setting-row-height);
    border-bottom: 1px solid var(--line);
    font-size: var(--text-lead);
  }
  .row > :first-child { margin-inline-end: auto; }
  .row .field { width: min(100%, 24rem); min-width: 0; flex: 0 1 24rem; }
  .compact { gap: var(--inline-gap); padding-block: var(--label-gap); box-sizing: border-box; }
  .locale { min-width: 0; max-width: min(58%, 22rem); }
  .companion { display: inline-flex; align-items: center; gap: var(--label-gap); font-size: var(--text-body); max-width: 100%; }
  .companion select {
    min-width: 0;
    min-height: var(--control-height);
    padding-inline: var(--control-padding);
    border: 0;
    border-radius: var(--radius-control);
    background: var(--control-fill);
    color: var(--fg);
    font: inherit;
    cursor: pointer;
  }
  .row input { font-family: var(--font-mono); }
  .row .field:has(:disabled) { opacity: .6; }
  [role="alert"] { color: var(--danger); }
  details {
    border-bottom: 1px solid var(--line);
  }
  summary {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: var(--row-size);
    cursor: pointer;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  summary span {
    display: flex;
    margin-right: 12px;
    color: var(--fg3);
  }
  details[open] summary span {
    transform: rotate(180deg);
  }
  .arguments {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 5px;
    padding: 0 12px 14px;
  }
  p {
    margin: 0;
    color: var(--fg3);
    font-size: var(--text-caption);
    line-height: 1.5;
  }
</style>
