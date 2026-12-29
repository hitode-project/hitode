<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import type { LaunchFlow } from "../lib/launch.svelte";
  import { nav } from "../lib/nav.svelte";
  import { reviewItems } from "../lib/save-review";
  import { formatAnchor } from "../lib/saves.svelte";

  let { flow, gameId }: { flow: LaunchFlow; gameId: string } = $props();
  const items = $derived(flow.profile ? reviewItems(flow.profile) : []);
  let selected = $state<number[]>([]);
</script>

<section aria-label={t("确认存档位置")}>
  <h2>{t("确认存档位置")}</h2>
  <p>{t("同步可能覆盖所选位置的数据。请只允许此游戏专用的文件、文件夹和注册表项。")}</p>
  {#if items.length}
    <div class="choices">
      {#each items as choice, i}
        <label>
          <input type="checkbox" bind:group={selected} value={i} disabled={flow.recovering} />
          <span>
            {#if choice.type === "location"}
              <small>{choice.item.kind === "directory" ? t("文件夹") : t("文件")}</small>
              <bdi>{formatAnchor(choice.item.anchor)} / {choice.item.path}</bdi>
            {:else}
              <small>{t("注册表项")}</small>
              <bdi>{choice.item.path}</bdi>
            {/if}
          </span>
        </label>
      {/each}
    </div>
  {:else if !flow.syncError}
    <p>{flow.profile ? t("请在存档页检查追踪位置。") : t("加载中")}</p>
  {/if}
  {#if flow.syncError}<p role="alert">{flow.syncError}</p>{/if}
  <div class="actions">
    {#if items.length}
      <button class="btn primary" disabled={!selected.length || flow.recovering}
        onclick={() => void flow.approveLocations([...selected])}>{t("允许所选位置并继续同步启动")}</button>
    {/if}
    <button class="btn quiet" disabled={flow.recovering}
      onclick={() => nav.replace({ name: "game-saves", gameId })}>{t("管理存档")}</button>
    <button class="btn quiet" disabled={flow.recovering}
      onclick={() => flow.skipLocationSync()}>{t("跳过同步直接启动")}</button>
    <button class="btn quiet" disabled={flow.recovering} onclick={() => flow.cancel(true)}>{t("取消")}</button>
  </div>
</section>

<style>
  section { flex: 0 0 auto; width: min(100%, 30rem); margin: 1rem auto; overflow-wrap: anywhere; }
  h2 { font-size: 1.1rem; }
  p, small { color: var(--fg2); }
  p[role="alert"] { color: var(--danger); }
  .choices { max-height: 32vh; overflow: auto; text-align: start; }
  label { display: flex; gap: 12px; padding: 10px; align-items: center; border-bottom: 1px solid var(--line); cursor: pointer; }
  small { display: block; }
  bdi { white-space: pre-wrap; }
  .btn { min-height: 40px; border-radius: var(--radius-pill); padding: 8px 16px; white-space: normal; }
  .actions { display: flex; flex-wrap: wrap; justify-content: center; gap: 8px; margin-top: 16px; }
</style>
