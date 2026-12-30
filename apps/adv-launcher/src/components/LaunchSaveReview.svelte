<script lang="ts">
  import { onMount } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import type { LaunchFlow } from "../lib/launch.svelte";
  import { nav } from "../lib/nav.svelte";
  import { cloudSync } from "../lib/save-sync.svelte";
  import { reviewItems } from "../lib/save-review";
  import { storageSize } from "../lib/storage";
  import { formatAnchor } from "../lib/saves.svelte";

  let { flow, gameId }: { flow: LaunchFlow; gameId: string } = $props();
  const items = $derived(flow.profile ? reviewItems(flow.profile) : []);
  const unresolved = $derived(items.some(choice => choice.type === "location" && !choice.item.resolvedPath));
  let selected = $state<number[]>([]);

  onMount(() => {
    if (!cloudSync.enabled) void cloudSync.refresh();
  });
</script>

<section aria-label={t("确认存档位置")}>
  <h2>{t("确认存档位置")}</h2>
  <p>{t("同步存档将写入此电脑上经你确认的位置。")}</p>
  <p>{t("同步可能覆盖所选位置的数据。请只允许此游戏专用的文件、文件夹和注册表项。")}</p>
  {#if items.length}
    <div class="choices">
      {#each items as choice, i}
        <label>
          <input type="checkbox" bind:group={selected} value={i} disabled={flow.recovering || (choice.type === "location" && !choice.item.resolvedPath)} />
          <span>
            {#if choice.type === "location"}
              <small>{choice.item.kind === "directory" ? t("文件夹") : t("文件")}</small>
              <bdi>{formatAnchor(choice.item.anchor)} / {choice.item.path}</bdi>
              {#if choice.item.resolvedPath}
                <small><bdi>{choice.item.resolvedPath}</bdi></small>
                {#if choice.item.existingFiles}
                  <small>{choice.item.existingTruncated
                    ? t("本机已有至少 {0} 个文件。允许后将先备份并检查冲突。", choice.item.existingFiles)
                    : t("本机已有 {0} 个文件（{1}）。允许后将先备份并检查冲突。", choice.item.existingFiles, storageSize(choice.item.existingBytes ?? 0))}</small>
                {/if}
              {:else}
                <small>{t("此电脑无法定位此路径。")}</small>
              {/if}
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
    {#if unresolved || (cloudSync.enabled && (flow.syncError || (flow.profile && !items.length)))}
      <button class="btn quiet" disabled={flow.recovering}
        onclick={() => nav.replace({ name: "save-sync" }, { browseCloud: true })}>{t("浏览云端存档（解密导出 ZIP）…")}</button>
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
  .choices { max-height: 32vh; overflow: auto; overscroll-behavior: contain; text-align: start; }
  label { display: flex; gap: 12px; padding: 10px; align-items: flex-start; border-bottom: 1px solid var(--line); cursor: pointer; }
  label input { flex: 0 0 auto; margin: 3px 0 0; }
  label > span { min-width: 0; display: grid; gap: 2px; }
  small { display: block; line-height: 1.4; }
  bdi { white-space: pre-wrap; line-height: 1.4; }
  .btn { white-space: normal; max-width: 100%; }
  .actions { display: flex; flex-wrap: wrap; align-items: center; justify-content: center; gap: 8px; margin-top: 16px; }
</style>
