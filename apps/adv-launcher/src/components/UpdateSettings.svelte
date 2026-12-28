<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import { updates } from "../lib/updates.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let { embedded = false }: { embedded?: boolean } = $props();

  const id = $props.id();
  const status = $derived(updates.status);
  const canInstall = $derived(typeof status === "object" && Boolean(status.latest && status.canInstall));
  const progressText = $derived.by(() => {
    switch (updates.installState) {
      case "downloading":
        return updates.percent !== null ? t("正在下载更新… {0}%", updates.percent) : t("正在下载更新…");
      case "verifying":
        return t("正在校验签名…");
      case "installing":
        return t("正在安装更新…");
      case "restarting":
        return t("正在重启…");
      default:
        return "";
    }
  });

  function setAutomatic(value: boolean): void {
    prefs.autoCheckUpdates = value;
    savePrefs();
  }
</script>

{#snippet rows()}
  <div class="row">
    <div class="label">
      <span>{embedded ? t("软件更新") : `${t("版本")} ${device.version}`}</span>
      <span class="meta" aria-live="polite">
        {#if updates.installing}{progressText}
        {:else if updates.installError && typeof status === "object"}{t("自动更新失败，请重试或手动下载")} · <a href={status.url} target="_blank" rel="noreferrer">{t("前往下载")}</a>
        {:else if status === "checking"}{t("正在检查…")}
        {:else if status === "failed"}{t("检查失败，请稍后再试")}
        {:else if status !== "idle" && status.latest}{t("有新版本 {0}", status.latest)} · <a href={status.url} target="_blank" rel="noreferrer">{canInstall ? t("更新说明") : t("前往下载")}</a>
        {:else if status !== "idle"}{t("已是最新版本")}
        {:else if embedded}{t("当前版本 {0}", device.version)}
        {/if}
      </span>
    </div>
    {#if canInstall}
      <button class="act primary-act" onclick={() => updates.install()} disabled={updates.installing}>
        {updates.installError ? t("重新更新") : t("立即更新")}
      </button>
    {:else}
      <button class="act" onclick={() => updates.check()} disabled={status === "checking" || updates.installing}>{t("检查更新")}</button>
    {/if}
  </div>
  <div class="row last">
    <div class="label">
      <span>{t("自动检查更新")}</span>
      <span class="meta">{t("每 24 小时最多检查一次")}</span>
    </div>
    <SettingsSwitch touch={device.touch} label={t("自动检查更新")} checked={prefs.autoCheckUpdates} onchange={setAutomatic} />
  </div>
{/snippet}

{#if embedded}
  <div class="embedded-updates">
    {@render rows()}
  </div>
{:else}
  <section class="sec" aria-labelledby={id}>
    <h2 {id}>{t("软件更新")}</h2>
    {@render rows()}
  </section>
{/if}

<style>
  h2 {
    margin: 0 0 4px;
    color: var(--fg3);
    font-size: 12px;
    font-weight: 500;
    letter-spacing: 0.06em;
  }
  .embedded-updates {
    margin-top: 14px;
    padding-top: 8px;
    border-top: 1px solid var(--line);
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: var(--row-height);
    padding: 6px 0;
    border-bottom: 1px solid var(--line);
    box-sizing: border-box;
  }
  .row.last {
    border-bottom: none;
    padding-bottom: 0;
  }
  .label {
    flex: 1 1 auto;
    min-width: 0;
    display: grid;
    gap: 2px;
    font-size: var(--row-size);
  }
  .meta { color: var(--fg3); font-size: 12px; }
  .meta:empty { display: none; }
  a { color: var(--accent); text-decoration: none; }
  a:hover { text-decoration: underline; }
  .act {
    flex: 0 0 auto;
    min-height: var(--action-height);
    padding: 0 var(--action-padding);
    border: 0;
    border-radius: var(--radius-pill);
    background: var(--control-fill);
    color: var(--accent);
    font: inherit;
    font-size: var(--action-size);
    font-weight: 500;
    cursor: pointer;
  }
  .act:not(.primary-act):hover:not(:disabled) {
    background: var(--sel);
  }
  .act.primary-act {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .act.primary-act:hover:not(:disabled) {
    filter: brightness(1.06);
  }
  .act:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .act:disabled { opacity: 0.55; cursor: default; }
</style>
