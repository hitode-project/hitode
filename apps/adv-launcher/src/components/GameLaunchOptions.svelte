<script lang="ts">
  import { validGuid } from "../lib/locale-profiles";
  import { tick } from "svelte";
  import { expand } from "../lib/transitions";
  import { displayWinPath } from "../lib/display-path";
  import { launchLabel, companionTools, tools, type ToolAction } from "../lib/windows-tools";
  import SelectFace from "./SelectFace.svelte";
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { call } from "../lib/bridge";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  const id = $props.id();
  let error = $state("");

  const settings = $derived(form.toolState.settings);
  const hasLocale = $derived(!!settings?.paths.localeEmulator);
  const profiles = $derived(form.toolState.profiles);
  const configured = $derived(companionTools.filter(tool => settings?.paths[tool]));

  let draft = $state<{ exe: string; edit: number; value: string }>();
  const customGuid = $derived(draft?.exe === form.exe && draft?.edit === form.localeEdit);
  let guidInput = $state<HTMLInputElement>();
  const leOverride = $derived(settings?.overrides.localeEmulator);
  const savedGuid = $derived(form.localeProfile);
  const inputGuid = $derived(customGuid ? draft?.value ?? "" : savedGuid);
  const knownProfile = $derived(profiles.find(p => p.guid.toLowerCase() === inputGuid.trim().toLowerCase()));
  const leChoice = $derived.by(() => {
    if (customGuid) return "custom";
    if (leOverride === false) return "off";
    if (knownProfile) return knownProfile.guid;
    if (savedGuid) return "custom";
    return "auto";
  });

  async function configure(action: Extract<ToolAction, { kind: "setLaunch" }>) {
    error = "";
    try {
      await form.toolState.run(action);
    } catch {
      error = t("无法读取设置或启动工具，请检查本机路径。");
    }
  }

  async function pickLocale(value: string) {
    error = "";
    if (value === "custom") {
      draft = { exe: form.exe, edit: form.localeEdit, value: "" };
      void form.setLocaleProfile("");
      await tick();
      guidInput?.select();
      return;
    }
    draft = undefined;
    const profile = profiles.find(p => p.guid === value);
    await form.setLocaleProfile(profile?.guid ?? "", value === "off", profile?.codepage ?? undefined);
  }

  function editGuid(value: string) {
    const clear = !!savedGuid || validGuid(inputGuid) || leOverride === true;
    draft = { exe: form.exe, edit: form.localeEdit, value };
    if (validGuid(value)) void form.setLocaleProfile(value.trim());
    else if (clear) void form.setLocaleProfile("");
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
      <input id={id + "-cwd"} dir="ltr"
        value={displayWinPath(form.workingDirectory)} placeholder={t("游戏目录")}
        autocomplete="off" spellcheck={false}
        oninput={e => form.setWorkingDirectory(e.currentTarget.value)} />
    </span>
  </div>
  {#if device.windowsNative}
    {#if hasLocale}
      <div class="row compact">
        <label for={id + "-le"}>Locale Emulator</label>
        <div class="le-select">
          <SelectFace>
            <select id={id + "-le"} disabled={form.toolState.busy} value={leChoice}
              onchange={event => void pickLocale(event.currentTarget.value)}>
              <option value="auto">{t("自动（按编码）")}</option>
              <option value="off">{t("选项|关闭")}</option>
              {#each profiles as profile (profile.guid)}
                <option value={profile.guid}>{profile.name}</option>
              {/each}
              <option value="custom">{t("自定义 GUID…")}</option>
            </select>
          </SelectFace>
        </div>
      </div>
      {#if leChoice === "custom"}
        <div class="row" transition:expand>
          <label for={id + "-guid"}>{t("配置 GUID")}</label>
          <span class="field input-wrap">
            <input bind:this={guidInput} id={id + "-guid"} dir="ltr" value={inputGuid} aria-invalid={!!inputGuid && !validGuid(inputGuid)}
              placeholder={t("留空使用默认方式")} autocomplete="off" spellcheck={false}
              oninput={e => editGuid(e.currentTarget.value)} />
          </span>
        </div>
        {#if inputGuid && !validGuid(inputGuid)}
          <p role="alert">{t("GUID 格式不正确。")}</p>
        {:else if inputGuid && !knownProfile}
          <p role="status">{t("LEConfig.xml 中未找到此 GUID。")}</p>
        {/if}
      {/if}
    {/if}
    {#if form.toolState.error}<p role="alert">{form.toolState.error}</p>{/if}
    {#if configured.length}
      <div class="row compact">
        <span>{t("随游戏启动")}</span>
        {#each configured as tool (tool)}
          {@const current = settings?.overrides[tool]}
          <label class="companion">
            {tools[tool].name}
            <SelectFace>
              <select disabled={form.toolState.busy} aria-label={launchLabel(tool)}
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
  .le-select { min-width: 0; max-width: min(100%, 24rem); }
  .le-select select,
  .companion select {
    min-width: 0;
    min-height: var(--control-height);
    padding-inline: var(--control-padding);
    border: 0;
    border-radius: var(--radius-control);
    background: var(--control-fill);
    color: var(--fg);
    font: inherit;
    font-size: var(--text-body);
    cursor: pointer;
  }
  .le-select select { max-width: 100%; text-overflow: ellipsis; }
  .companion { display: inline-flex; align-items: center; gap: var(--label-gap); font-size: var(--text-body); max-width: 100%; }
  .row input { font-family: var(--font-mono); }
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
