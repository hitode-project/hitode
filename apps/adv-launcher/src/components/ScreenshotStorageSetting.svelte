<script lang="ts">
  import { onMount } from "svelte";
  import { gameStorage } from "../lib/game-storage.svelte";
  import StorageRow from "./StorageRow.svelte";
  import { t } from "../lib/i18n.svelte";

  onMount(() => {
    void gameStorage.refresh().catch(console.error);
  });
</script>

<StorageRow label={t("管理截图")} page="screenshot-storage"
  bytes={gameStorage.measured && gameStorage.screenshotBytes > 0 ? gameStorage.screenshotBytes : undefined}
  unused={gameStorage.orphanScreenshotBytes} />
