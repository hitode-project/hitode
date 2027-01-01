<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { runtimeInstall } from "../lib/runtime-install.svelte";
  import { storageSize } from "../lib/storage";

  const step = $derived(runtimeInstall.step);
  const percent = $derived(
    step?.stage === "download" && step.total ? Math.min(100, Math.floor((step.bytes * 100) / step.total)) : null,
  );
  const label = $derived(
    step?.stage !== "download" ? t("正在安装运行库")
      : step.total ? t("正在下载 {0} / {1}", storageSize(step.bytes), storageSize(step.total))
      : step.bytes ? t("已下载 {0}", storageSize(step.bytes))
      : t("正在连接…"),
  );
</script>

<!-- How far the download of a component is, the same for every component. -->
{#if step}
  <div class="component-progress">
    <div class="text">
      <span>{label}</span>
      {#if percent !== null}<span class="percent">{percent}%</span>{/if}
    </div>
    {#if percent !== null}
      <progress max="100" value={percent} aria-label={t("正在安装运行库")}></progress>
    {:else}
      <progress aria-label={label}></progress>
    {/if}
  </div>
{/if}

<style>
  .component-progress { display: grid; gap: 8px; min-width: 0; }
  .text {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    font-size: var(--text-caption);
    line-height: 1.5;
    color: var(--fg2);
    font-variant-numeric: tabular-nums;
  }
  .text span:first-child { min-width: 0; overflow-wrap: anywhere; }
  .percent { flex: none; }
  progress { display: block; width: 100%; height: 6px; accent-color: var(--accent); }
</style>
