<script lang="ts">
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { onMount } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import { WindowsToolsState } from "../lib/windows-tools.svelte";
  import { launchLabel, toolIds, tools, type ToolAction } from "../lib/windows-tools";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import AnkiSetting from "./AnkiSetting.svelte";

  const toolState = new WindowsToolsState();
  const settings = $derived(toolState.settings);
  const busy = $derived(toolState.busy);
  let status = $state("");
  let error = $state("");

  // Preserve the executable and its folder when the full path is too long.
  function displayPath(path: string) {
    return path.length > 48 ? "…\\" + path.split("\\").slice(-2).join("\\") : path;
  }

  async function run(action: ToolAction) {
    if (busy) return;
    status = error = "";
    try {
      await toolState.run(action);
      if (action.kind === "start") status = t("已启动 {0}", tools[action.tool].name);
    } catch (reason) {
      if (reason === "tool_running" && action.kind === "start") status = t("{0} 已在运行", tools[action.tool].name);
      else if (reason === "invalid_tool" && action.kind !== "list") error = t("请选择已安装的 {0}。", tools[action.tool].file);
      else error = t("无法读取设置或启动工具，请检查本机路径。");
    }
  }

  let heading: HTMLElement;
  onMount(() => {
    if (nav.visit.focusTools) {
      nav.visit.focusTools = false;
      requestAnimationFrame(() => revealControl(heading));
    }
  });
</script>

<section class="sec" aria-labelledby="g-tools">
  <h2 id="g-tools" bind:this={heading} tabindex="-1">{t("外部工具")}</h2>
  {#each toolIds as tool}
    {@const path = settings?.paths[tool]?.replace(/^\\\\\?\\/, "")}
    {@const name = tools[tool].name}
    <div class="row">
      <span class="tool">{name}
        <span class="path" title={path}>{path ? displayPath(path) : t("未设置")}</span>
      </span>
      <div class="row-acts">
        {#if path && tool !== "localeEmulator"}
          <button class="quiet" disabled={busy} aria-label={t("启动 {0}", name)}
            onclick={() => run({ kind: "start", tool })}>{t("启动")}</button>
        {/if}
        <button class="quiet" disabled={busy} aria-label={t("选择 {0}", tools[tool].file)}
          onclick={() => run({ kind: "choose", tool })}>{path ? t("更换") : t("选择…")}</button>
        {#if path}
          <button class="quiet" disabled={busy} aria-label={t("移除 {0}", name)}
            onclick={() => run({ kind: "remove", tool })}>{t("移除")}</button>
        {/if}
      </div>
    </div>
    {#if tool === "localeEmulator"}
      <p>{path
        ? t("LEConfig.xml 中有 {0} 个配置，可在游戏卡片上选择转区。", toolState.profiles.length)
        : t("选择 LEProc.exe 后，可在游戏卡片上选择转区。")}</p>
    {:else}
      <div class="auto">
        <span>{t("随游戏启动")}</span>
        <SettingsSwitch label={launchLabel(tool)} disabled={busy || !path}
          checked={!!settings?.defaults[tool]}
          onchange={enabled => run({ kind: "setLaunch", tool, enabled })} />
      </div>
    {/if}
  {/each}
  {#if error || toolState.error}<p role="alert">{error || toolState.error}</p>{/if}
  {#if status}<p role="status">{status}</p>{/if}
  <p>{t("路径和启动偏好仅保存在本机。可在单个游戏中单独设置，已运行的工具不会重复启动。")}</p>
  <AnkiSetting />
</section>

<style>
  .sec { font-size: var(--text-lead); }
  h2, p, .path { margin: 0; font-size: var(--text-caption); color: var(--fg3); line-height: 1.5; }
  .row, .row-acts { display: flex; align-items: center; flex-wrap: wrap; gap: var(--inline-gap); }
  .row { min-height: var(--setting-row-height); padding-block: var(--label-gap); box-sizing: border-box; }
  .row-acts { margin-inline-start: auto; justify-content: flex-end; }
  .auto {
    display: flex;
    align-items: center;
    justify-content: space-between;
    min-height: var(--setting-row-height);
    border-bottom: 1px solid var(--line);
    color: var(--fg2);
    font-size: var(--text-body);
  }
  .tool { flex: 1 1 9rem; min-width: 0; }
  .path { display: block; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  p { margin-block: var(--label-gap); }
  [role="status"] { color: var(--accent); }
  [role="alert"] { color: var(--danger); }
</style>
