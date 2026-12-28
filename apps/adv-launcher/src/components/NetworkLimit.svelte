<script lang="ts">
  import { onMount } from "svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { LIMITS, network, networkError } from "../lib/network.svelte";
  import { storageSize } from "../lib/storage";

  let { onchange }: { onchange: () => void } = $props();
  let busy = $state(false);
  let problem = $state("");

  onMount(() => void Promise.all([network.load(), network.loadGames()]).catch((error) => (problem = networkError(error))));

  async function set(limit: number, clearAfterPlay: boolean) {
    busy = true;
    problem = "";
    try {
      await network.setLimit(limit, clearAfterPlay);
    } catch (error) {
      problem = networkError(error);
    } finally {
      busy = false;
      onchange();
    }
  }
</script>

{#if network.games.length}
  <section>
    <h3>{t("网络存储")}</h3>
    {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
    <label class="row">
      <span>{t("共享缓存上限")}</span>
      <select disabled={busy} value={network.limit} onchange={(event) => void set(Number(event.currentTarget.value), network.clearAfterPlay)}>
        {#each LIMITS as limit (limit)}<option value={limit}>{storageSize(limit)}</option>{/each}
      </select>
    </label>
    <div class="row">
      <span>{t("退出后清除缓存")}</span>
      <SettingsSwitch touch={device.touch} label={t("退出后清除缓存")} checked={network.clearAfterPlay} onchange={(on) => void set(network.limit, on)} />
    </div>
  </section>
{/if}

<style>
  section { margin: 18px 0; }
  h3 { margin: 0 0 4px; font-size: 14px; }
  .destructive { color: var(--danger); }
  .row { min-height: var(--row-height); display: flex; align-items: center; justify-content: space-between; gap: 12px; border-bottom: 1px solid var(--line); font-size: var(--row-size); }
  select { height: 34px; padding: 0 8px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--fg); font-size: 14px; }
  :global(:root[data-device="phone"]) select { height: 44px; }
</style>
