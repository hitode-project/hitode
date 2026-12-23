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
    <h3>{t("网络存储")}</h3>
    <p class="sub path">{game.server ?? t("服务器已移除")} / {game.path}</p>
    {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
    {#if progress}
      <p role="status">{t("正在下载 {0} / {1}", storageSize(progress.bytes), storageSize(progress.total))}</p>
      <button class="secondary" onclick={() => network.cancel()}>{t("暂停")}</button>
    {:else}
      <p class="sub">{game.offline ? t("已全部下载，可离线游玩")
        : t(game.kept ? "下载未完成：{0} / {1}" : "已下载 {0} / {1}", storageSize(game.cached), storageSize(game.total))}</p>
      <div class="acts">
        {#if !game.offline}
          <button class="secondary" disabled={busy || !game.server} onclick={download}>
            {t(game.kept ? "继续下载（还需 {0}）" : "全部下载（还需 {0}）", storageSize(game.total - game.cached))}
          </button>
        {/if}
        <button class="quiet" disabled={busy || !game.server || (game.cached === 0 && !game.kept)} onclick={() => void run(() => network.free(id))}>{t("释放空间")}</button>
        <span class="sub">{t("不影响存档")}</span>
      </div>
    {/if}
  </section>
{/if}

<style>
  section { margin-top: 18px; }
  .destructive { color: var(--danger); }
  h3 { margin: 0 0 6px; font-size: 14px; }
  p { margin: 6px 0; }
  .sub { font-size: 12.5px; color: var(--fg3); }
  .acts > .quiet { min-height: 44px; padding: 0 12px; box-sizing: border-box; display: inline-flex; align-items: center; }
  .path { overflow-wrap: anywhere; }
  .acts { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; margin: 10px 0; }
</style>
