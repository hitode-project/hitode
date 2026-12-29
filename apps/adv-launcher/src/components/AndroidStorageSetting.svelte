<script lang="ts">
  import { onMount } from "svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";

  onMount(() => {
    if (device.platform === "android") void androidStorage.refresh();
  });
</script>

{#if device.platform === "android" && androidStorage.supported}
  <div class="row">
    <span class="t">{t("访问外部文件夹")}</span>
    <span class="state">{t(androidStorage.granted ? "已开启" : "未开启")}</span>
    <button
      class="quiet"
      disabled={androidStorage.busy}
      onclick={() => void androidStorage.request(androidStorage.granted)}
    >
      {t(androidStorage.granted ? "设置" : "去授权")}
    </button>
  </div>
{/if}

<style>
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .state {
    margin-left: auto;
    color: var(--fg3);
    font-size: 13px;
    white-space: nowrap;
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .quiet {
    box-sizing: border-box;
    height: var(--action-height);
    padding: 0 var(--action-padding);
    display: flex;
    align-items: center;
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: nowrap;
  }
</style>
