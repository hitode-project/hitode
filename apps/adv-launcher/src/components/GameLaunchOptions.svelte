<script lang="ts">
  import { nav } from "../lib/nav.svelte";
  import SelectFace from "./SelectFace.svelte";
  import { onMount, tick } from "svelte";
  import { launchLabel, toolIds, windowsTools, type ToolSettings, type ToolAction, type Tool } from "../lib/windows-tools";
  import SettingsSeg from "./SettingsSeg.svelte";
  import { expand } from "../lib/transitions";
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { call } from "../lib/bridge";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  const id = $props.id();
  let error = $state("");

  let settings = $state<ToolSettings>();
  let saving = $state(false);
  const shared = $derived(settings?.paths.localeEmulator);
  const useShared = $derived(form.nativeOptions?.useGlobalLocale === true);
  const selected = $derived(useShared || !!form.nativeOptions?.localeEmulator);
  const emulated = $derived(form.supportsLocale && (rule("localeEmulator") ?? settings?.defaults.localeEmulator ?? false));

  function rule(tool: Tool) {
    return settings?.overrides[tool] ?? (tool === "localeEmulator" && selected ? true : undefined);
  }

  async function configure(action: ToolAction) {
    if (saving) return;
    saving = true;
    error = "";
    try {
      settings = await windowsTools(action, form.game.id);
      if (action.kind === "setLaunch" && action.tool === "localeEmulator") {
        if (action.enabled === null && selected) form.nativeOption("localeEmulator", "");
        else if (useShared) form.nativeOption("localeEmulator", "");
      }
    } catch {
      error = t("无法读取设置或启动工具，请检查本机路径。");
    } finally {
      saving = false;
    }
  }

  onMount(() => {
    if (device.windowsNative) void configure({ kind: "list" });
  });

  type Profile = { guid: string; name: string };
  let profiles = $state<Profile[]>([]);
  let custom = $state(false);
  let guidInput = $state<HTMLInputElement>();
  const guid = $derived(form.nativeOptions?.localeProfile ?? "");
  const known = $derived(profiles.find(p => p.guid === guid.toLowerCase()));
  const choice = $derived(custom ? "custom" : known?.guid ?? (guid ? "custom" : ""));

  $effect(() => {
    const exe = form.nativeOptions?.localeEmulator || shared;
    form.exe;
    profiles = [];
    custom = false;
    if (!device.windowsNative || !emulated || !exe) return;
    let active = true;
    void call<Profile[]>("windows_locale_profiles", { exe }, []).then(list => {
      if (active) profiles = list;
    }).catch(() => { /* Manual GUID entry remains available. */ });
    return () => { active = false; };
  });

  async function selectProfile(value: string) {
    custom = value === "custom";
    if (!custom) form.nativeOption("localeProfile", value);
    else {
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
        value={form.nativeOptions?.workingDirectory ?? ""} placeholder={t("游戏目录")}
        autocomplete="off" spellcheck={false}
        oninput={e => form.nativeOption("workingDirectory", e.currentTarget.value)} />
    </span>
  </div>
  {#if device.windowsNative}
    {#each toolIds as tool}
      {@const label = launchLabel(tool)}
      {@const le = tool === "localeEmulator"}
      {@const current = rule(tool)}
      <div class="row">
        <span>{label}</span>
        {#if le && !form.supportsLocale}
          <span class="shared">{t("由 Windows 直接启动，不转区")}</span>
        {:else if settings?.paths[tool] || (le && selected)}
          <fieldset disabled={saving}>
            <SettingsSeg variant="sheet" {label}
              value={current == null ? "inherit" : current ? "on" : "off"}
              options={[
                { value: "inherit", label: t("跟随全局（{0}）", settings?.defaults[tool] ? t("开") : t("关")) },
                { value: "on", label: t("开") }, { value: "off", label: t("关") },
              ]}
              onpick={value => configure({ kind: "setLaunch", tool, enabled: value === "inherit" ? null : value === "on" })} />
          </fieldset>
        {:else if le}
          <button class="quiet" disabled={saving} onclick={chooseLauncher}>{t("选择 LEProc.exe")}</button>
        {/if}
        {#if settings && (le ? form.supportsLocale && !shared : !settings.paths[tool])}
          <button class="quiet" aria-label={t("设置 {0}…", label)}
            onclick={() => nav.go({ name: "settings" }, { focusTools: true })}>{t("去设置…")}</button>
        {/if}
      </div>
    {/each}
    {#if emulated}
      <div class="profile" transition:expand>
        <div class="row">
          <span>{t("转区工具")}</span>
          {#if form.nativeOptions?.localeEmulator && shared}
            <button class="quiet" title={shared} onclick={() => form.useGlobalLocale()}>{t("使用全局转区工具")}</button>
          {:else if !form.nativeOptions?.localeEmulator}
            <span class="shared" title={shared}>{t("跟随全局（{0}）", shared ? "LEProc.exe" : t("未设置"))}</span>
          {/if}
          <button class="quiet" disabled={saving} onclick={chooseLauncher} title={form.nativeOptions?.localeEmulator}>
            {form.nativeOptions?.localeEmulator ? "LEProc.exe" : t("选择 LEProc.exe")}
          </button>
        </div>
        <div class="row">
          <label for={id + "-profiles"}>{t("转区配置")}</label>
          <SelectFace>
            <select id={id + "-profiles"} value={choice} onchange={e => selectProfile(e.currentTarget.value)}>
              <option value="">{t("默认")}</option>
              {#each profiles as profile (profile.guid)}
                <option value={profile.guid}>{profile.name}</option>
              {/each}
              <option value="custom">{t("自定义 GUID…")}</option>
            </select>
          </SelectFace>
        </div>
        {#if choice === "custom"}
        <div class="row">
          <label for={id + "-profile"}>{t("转区配置 GUID")}</label>
          <span class="field input-wrap">
            <input bind:this={guidInput} id={id + "-profile"} dir="ltr" value={form.nativeOptions?.localeProfile ?? ""}
              placeholder={t("留空使用默认方式")} autocomplete="off" spellcheck={false}
              oninput={e => form.nativeOption("localeProfile", e.currentTarget.value.trim())} />
          </span>
        </div>
        {/if}
        <p>{t("工作目录和附加参数由 Locale Emulator 配置决定。")}</p>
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
  select { max-width: min(52vw, 22rem); }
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
  fieldset { border: 0; margin: 0; padding: 0; min-width: 0; }
  .shared { color: var(--fg2); font-size: var(--text-body); }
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
