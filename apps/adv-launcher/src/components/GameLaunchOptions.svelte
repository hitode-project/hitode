<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { call } from "../lib/bridge";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  const id = $props.id();
  let error = $state("");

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
    <label class="t" for={id + "-cwd"}>{t("工作目录")}</label>
    <input id={id + "-cwd"} class="mono" dir="ltr" disabled={!!form.nativeOptions?.localeEmulator}
      value={form.nativeOptions?.workingDirectory ?? ""} placeholder={t("游戏目录")}
      oninput={e => form.nativeOption("workingDirectory", e.currentTarget.value)} />
  </div>
  <button class="quiet" onclick={copyCommand}>{t(copied === form.exe ? "已复制" : "复制启动命令")}</button>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if form.supportsLocale || form.nativeOptions?.localeEmulator}
    <div class="row">
      <span class="t">{t("转区工具")}</span>
      <button class="quiet" onclick={chooseLauncher} title={form.nativeOptions?.localeEmulator}>
        {form.nativeOptions?.localeEmulator ? "LEProc.exe" : t("选择 LEProc.exe")}
      </button>
      {#if form.nativeOptions?.localeEmulator}
        <button class="quiet" onclick={() => form.nativeOption("localeEmulator", "")}>{t("移除")}</button>
      {/if}
    </div>
    {#if form.nativeOptions?.localeEmulator}
      <div class="arguments">
        <label for={id + "-profile"}>{t("转区配置 GUID")}</label>
        <input id={id + "-profile"} dir="ltr" value={form.nativeOptions.localeProfile ?? ""}
          placeholder={t("留空使用默认方式")}
          oninput={e => form.nativeOption("localeProfile", e.currentTarget.value.trim())} />
        <p>{t("工作目录和附加参数由 Locale Emulator 配置决定。")}</p>
      </div>
    {/if}
  {/if}
{/if}

<style>
  details {
    border-bottom: 1px solid var(--line);
  }
  summary {
    min-height: 52px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 14px;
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
    font-size: 12px;
    line-height: 1.5;
  }
</style>
