<script lang="ts">
  import { on } from "svelte/events";
  import { device } from "../lib/device.svelte";
  import { pendingLocations, hasTrackedSaves } from "../lib/save-review";
  import Icon from "./Icon.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { cloudSync, getGameSyncInfo } from "../lib/save-sync.svelte";
  import {
    getSaveProfile,
    formatSetName,
    listSaveSetNames,
    switchSaveSet,
    type GameSaveSetsBrief,
  } from "../lib/saves.svelte";

  let { gameId }: { gameId: string } = $props();

  const unlinked = $derived(library.get(gameId)?.offline === "unlinked");
  let view = $state<GameSaveSetsBrief | null>(null);
  let switching = $state(false);
  let error = $state("");

  function openSaves() {
    library.focus = gameId;
    nav.go({ name: "game-saves", gameId });
  }

  async function load(id: string) {
    try {
      const next = await listSaveSetNames(id);
      if (id === gameId) view = next;
    } catch {
      if (id === gameId) view = null;
    }
  }

  $effect(() => {
    const id = gameId;
    view = null;
    error = "";
    if (!unlinked) void load(id);
  });

  let review = $state("");
  $effect(() => {
    review = "";
    if (unlinked || !device.windowsNative) return;
    const id = gameId;
    // A native session can finish while this detail page stays mounted.
    void library.get(id)?.lastPlayed;
    let active = true;
    void getSaveProfile(id).then((profile) => {
      const count = pendingLocations(profile);
      if (active && count) review = hasTrackedSaves(profile) ? t("待确认 {0} 项", count) : t("尚未追踪 · 待确认 {0} 项", count);
    }).catch(() => {});
    return () => { active = false; };
  });

  const activeSet = $derived(
    view?.sets.find((s) => s.setId === view?.activeSetId) ?? view?.sets[0] ?? null,
  );
  const pendingCloud = $derived(cloudSync.pendingFor(gameId));

  let syncedFrom = $state<string | null>(null);
  $effect(() => {
    syncedFrom = null;
    if (unlinked || !device.saveSync) return;
    const id = gameId;
    const setId = view?.activeSetId;
    void library.get(id)?.lastPlayed;
    void cloudSync.status?.lastSyncedAt;
    let active = true;
    const refresh = () => {
      void getGameSyncInfo(id, setId).then((info) => {
        if (!active) return;
        syncedFrom = info.syncedIn ? (info.fromDeviceName?.trim() ?? "") : null;
      }).catch(() => {
        if (active) syncedFrom = null;
      });
    };
    refresh();
    const stop = on(window, "focus", refresh);
    return () => { active = false; stop(); };
  });
  const syncedLabel = $derived(
    syncedFrom === null ? "" : syncedFrom ? t("来自「{0}」", syncedFrom) : t("已同步存档"),
  );

  async function onPick(nextSetId: string) {
    if (!view || nextSetId === view.activeSetId || switching) return;
    switching = true;
    error = "";
    try {
      // Never clears live saves from here: switching to an empty set needs
      // the confirmation on the saves page.
      await switchSaveSet(gameId, nextSetId, false, false);
    } catch (e) {
      error = String(e);
    } finally {
      await load(gameId);
      switching = false;
    }
  }
</script>

<dt class="save-dt">{t("存档")}</dt>
<dd class="save-dd">
  {#if unlinked}
    {#if cloudSync.enabled}
      <button class="save-link" onclick={() => nav.go({ name: "save-sync" }, { browseCloud: true })}>{t("浏览存档…")}</button>
    {:else}
      <span>{t("尚未关联本机游戏文件夹")}</span>
    {/if}
  {:else if view?.hasPendingTx}
    <button class="save-link warn" onclick={openSaves}>
      {t("需要恢复存档")} ›
    </button>
  {:else if view && activeSet && view.sets.length > 1}
    <span class="save-ctrl">
      <label class="save-pick" class:disabled={switching}>
        <span class="save-val ellipsis">
          {formatSetName(activeSet.name)}{view.temporaryRevertTo ? ` (${t("仅本次游玩")})` : ""}
        </span>
        <Icon name="chevron-down" size={12} stroke={1.6} />
        <select
          aria-label={t("存档集")}
          disabled={switching}
          value={view.activeSetId}
          onchange={(e) => void onPick(e.currentTarget.value)}
        >
          {#each view.sets as set (set.setId)}
            <option value={set.setId}>
              {formatSetName(set.name)}{view.temporaryRevertTo && set.setId === view.activeSetId ? ` (${t("仅本次游玩")})` : ""}
            </option>
          {/each}
        </select>
      </label>
      <button
        class="save-link"
        class:warn={pendingCloud?.reason === "auth" || pendingCloud?.reason === "conflict"}
        onclick={openSaves}
      >
        {#if pendingCloud}
          <span
            class="pending-dot"
            class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
            aria-hidden="true"
          ></span>
          <span>{t("待上传")}</span>
        {:else}
          {t("管理")}
        {/if} ›
      </button>
    </span>
    {#if error}
      <button class="save-link warn" title={error} onclick={openSaves}>
        {t("切换失败，请在存档页处理")} ›
      </button>
    {/if}
  {:else if view?.temporaryRevertTo && activeSet}
    <button class="save-link" onclick={openSaves}>
      {#if pendingCloud}
        <span
          class="pending-dot"
          class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
          aria-hidden="true"
        ></span>
      {/if}
      {formatSetName(activeSet.name)} ({t("仅本次游玩")}) ›
    </button>
  {:else}
    <button
      class="save-link"
      class:warn={pendingCloud?.reason === "auth" || pendingCloud?.reason === "conflict"}
      onclick={openSaves}
    >
      {#if pendingCloud}
        <span
          class="pending-dot"
          class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
          aria-hidden="true"
        ></span>
        <span>{t("待上传")}</span>
      {:else}
        {t("管理")}
      {/if} ›
    </button>
  {/if}
  {#if syncedLabel}
    <button class="save-link synced" title={syncedLabel} onclick={openSaves}>
      <span class="synced-dot" aria-hidden="true"></span>
      <span class="ellipsis">{syncedLabel}</span>
    </button>
  {/if}
  {#if review}
    <button class="save-link" onclick={openSaves}><span class="pending-dot" aria-hidden="true"></span><span class="ellipsis">{review}</span> ›</button>
  {/if}
</dd>

<style>
  .save-dt {
    color: var(--fg3);
  }
  .save-dd {
    margin: 0;
    color: var(--fg);
    text-align: right;
    font-variant-numeric: tabular-nums;
    display: flex;
    flex-direction: column;
    align-items: flex-end;
    gap: 4px;
    min-width: 0;
  }
  .save-ctrl {
    display: inline-flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    max-width: 100%;
    min-width: 0;
  }
  .save-pick {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin: -3px 0 -3px -6px;
    padding: 3px 6px 3px 8px;
    border-radius: 6px;
    color: var(--fg);
    cursor: pointer;
    min-width: 0;
    max-width: 100%;
  }
  .save-pick.disabled {
    opacity: 0.55;
    cursor: default;
  }
  .save-pick :global(svg) {
    flex: 0 0 auto;
    color: var(--fg3);
  }
  .save-pick:hover:not(.disabled) {
    background: var(--hover);
  }
  .save-pick:has(select:focus-visible) {
    outline: 2px solid var(--accent);
  }
  .save-pick select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .save-val {
    min-width: 0;
  }
  .ellipsis {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .save-link {
    all: unset;
    display: inline-flex;
    align-items: center;
    max-width: 100%;
    min-width: 0;
    font-size: inherit;
    color: var(--fg2);
    cursor: pointer;
    white-space: nowrap;
  }
  .save-link:hover {
    color: var(--fg);
  }
  .save-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .save-link.warn {
    color: var(--danger);
    font-weight: 500;
  }
  .save-link.synced {
    font-size: var(--text-caption);
    color: var(--fg2);
  }
  .synced-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--ok);
    margin-inline-end: 5px;
    flex: 0 0 auto;
  }
  .pending-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    margin-right: 5px;
    flex: 0 0 auto;
  }
  .pending-dot.danger {
    background: var(--danger);
  }
</style>
