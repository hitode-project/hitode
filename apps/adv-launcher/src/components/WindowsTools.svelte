<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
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
  function shortenPath(path: string) {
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
      else if (reason === "locale_config") error = t("无法读取或更新 LEConfig.xml。");
      else if (reason === "invalid_tool" && action.kind !== "list") error = t("请选择已安装的 {0}。", tools[action.tool].file);
      else error = t("无法读取设置或启动工具，请检查本机路径。");
    }
  }
</script>

<section class="sec" aria-labelledby="g-tools">
  <h2 id="g-tools">{t("外部工具")}</h2>
  {#each toolIds as tool}
    {@const path = displayWinPath(settings?.paths[tool])}
    {@const name = tools[tool].name}
    <div class="row">
      <span class="tool">{name}
        <span class="path" title={path}>{path ? shortenPath(path) : t("未设置")}</span>
      </span>
      <div class="row-acts">
        {#if tool === "localeEmulator"}
          {#if path}<span class="hint">{t("LEConfig.xml · {0} 个配置", toolState.profiles.length)}</span>{/if}
        {:else}
          <div class="auto">
            <span>{t("随游戏启动")}</span>
            <SettingsSwitch label={launchLabel(tool)} disabled={busy || !path}
              checked={!!settings?.defaults[tool]}
              onchange={enabled => run({ kind: "setLaunch", tool, enabled })} />
          </div>
        {/if}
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
  {/each}
  {#if error || toolState.error}<p role="alert">{error || toolState.error}</p>{/if}
  {#if status}<p role="status">{status}</p>{/if}
  <AnkiSetting />
</section>

<style>
  .sec { font-size: var(--text-lead); }
  h2, p, .path, .hint { margin: 0; font-size: var(--text-caption); color: var(--fg3); line-height: 1.5; }
  .row, .row-acts { display: flex; align-items: center; flex-wrap: wrap; gap: var(--inline-gap); }
  .row { border-bottom: 1px solid var(--line); min-height: var(--setting-row-height); padding-block: var(--label-gap); box-sizing: border-box; }
  .row-acts { margin-inline-start: auto; justify-content: flex-end; }
  .auto { display: inline-flex; align-items: center; gap: var(--label-gap); color: var(--fg2); font-size: var(--text-body); }
  .tool { flex: 1 1 9rem; min-width: 0; }
  .path { display: block; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  p { margin-block: var(--label-gap); }
  [role="status"] { color: var(--accent); }
  [role="alert"] { color: var(--danger); }
</style>
