<script lang="ts">
  import { onMount } from "svelte";
  import { device } from "../lib/device.svelte";
  import { gameStorage } from "../lib/game-storage.svelte";
  import StorageRow from "./StorageRow.svelte";
  import { t } from "../lib/i18n.svelte";

  onMount(() => { void gameStorage.refresh().catch(console.error); });

  const mobile = $derived(device.platform === "android" || device.platform === "ios");
  const visible = $derived(mobile || !gameStorage.measured || gameStorage.total > 0);
</script>

{#if visible}
  <StorageRow label={t("管理游戏存储")} page="game-storage" bytes={gameStorage.measured ? gameStorage.total : undefined} unused={gameStorage.orphanBytes} />
{/if}
