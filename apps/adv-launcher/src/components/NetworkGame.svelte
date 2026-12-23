<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import { isCancelled, network, networkError, type NetworkProgress } from "../lib/network.svelte";
  import { storageSize } from "../lib/storage";

  /** `onchange` runs after the copy's size changed. */
  let { id, onchange }: { id: string; onchange: () => void } = $props();
  const game = $derived(network.games.find((item) => item.id === id));
  let progress = $state<NetworkProgress | null>(null);
  let busy = $state(false);
  let problem = $state("");

  onMount(() => void network.loadGames().catch((error) => (problem = networkError(error))));
  onDestroy(() => { if (progress) network.cancel(); });

  async function run(work: () => Promise<void>) {
    busy = true;
    problem = "";
    try {
      await work();
    } catch (error) {
      if (!isCancelled(error)) problem = networkError(error);
    } finally {
      busy = false;
      progress = null;
      onchange();
    }
  }

  function download() {
    if (!game) return;
    progress = { files: 0, bytes: 0, total: game.total };
    void run(() => network.download(id, (step) => { if (progress) progress = step; }));
  }
</script>

{#if game}
  <section class="group">
    <h3>{t("网络游戏")}</h3>
    <p class="sub path">{game.server ?? t("服务器已移除")} / {game.path}</p>
    {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
    {#if progress}
      <p role="status">{t("正在下载 {0} / {1}", storageSize(progress.bytes), storageSize(progress.total))}</p>
      <button class="secondary" onclick={() => network.cancel()}>{t("取消")}</button>
    {:else}
      <p class="sub">{game.offline ? t("已全部下载，可以离线玩") : t("已下载 {0} / {1}", storageSize(game.cached), storageSize(game.total))}</p>
      <div class="acts">
        {#if !game.offline}
          <button class="secondary" disabled={busy || !game.server} onclick={download}>{t("全部下载（还需 {0}）", storageSize(game.total - game.cached))}</button>
        {/if}
        <button class="quiet" disabled={busy || !game.server || game.cached === 0} onclick={() => void run(() => network.free(id))}>{t("释放空间")}</button>
      </div>
      <p class="sub">{t("释放空间只清除能重新下载的内容，不影响存档和改动过的文件。")}</p>
    {/if}
  </section>
{/if}

<style>
  h3 { margin: 0 0 6px; font-size: 14px; }
  p { margin: 6px 0; }
  .path { overflow-wrap: anywhere; }
  .acts { display: flex; flex-wrap: wrap; gap: 10px; margin: 10px 0; }
</style>
