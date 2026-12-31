<script lang="ts">
  import { storageSize } from "../lib/storage";
  import { t } from "../lib/i18n.svelte";
  import { formatSaveTime, formatSetName } from "../lib/saves.svelte";
  import type {
    CompatMismatch,
    CompatResolution,
    ConflictResolution,
    SyncConflict,
  } from "../lib/save-sync.svelte";

  let {
    conflict = null,
    compat = null,
    forLaunch = false,
    oneOnly = false,
    busy = false,
    error = "",
    onResolveConflict,
    onResolveCompat,
    onCancel,
  }: {
    conflict?: SyncConflict | null;
    compat?: CompatMismatch | null;
    /** When true, action buttons explicitly say "启动" (e.g. "使用本机存档启动"). */
    forLaunch?: boolean;
    /** The other side is the game's server, which holds one save set. */
    oneOnly?: boolean;
    busy?: boolean;
    error?: string;
    onResolveConflict?: (resolution: ConflictResolution) => void | Promise<void>;
    onResolveCompat?: (resolution: CompatResolution) => void | Promise<void>;
    onCancel?: () => void;
  } = $props();

  let choosingKeepBoth = $state(false);
  /** The revision that the player picked, or `null` for the save of this device. */
  let picked = $state<string | null>(null);

  $effect(() => {
    void compat;
    choosingKeepBoth = false;
    picked = conflict?.local ? null : (conflict?.remoteBranches[0]?.revId ?? null);
  });

  /** With more than two saves the rows are the choice, however many devices there are. */
  const many = $derived((conflict?.remoteBranches.length ?? 0) > 1);
  /** Tells apart devices with the same name. */
  const branchName = (branch: SyncConflict["remoteBranches"][number]) =>
    conflict?.remoteBranches.some((other) => other !== branch && other.deviceName === branch.deviceName)
      ? `${branch.deviceName} (${branch.revId.slice(-4).toUpperCase()})`
      : branch.deviceName;
  const primaryRemote = $derived(conflict?.remoteBranches[0] ?? null);

  const usePicked = () =>
    onResolveConflict?.(picked === null ? { choice: "keepLocal" } : { choice: "useRemote", revId: picked });

  function keepAll() {
    if (conflict?.kind === "remoteDivergence") {
      if (picked !== null) void onResolveConflict?.({ choice: "keepAllRemote", launchRevId: picked });
    } else {
      void onResolveConflict?.({
        choice: "keepBoth",
        launchSide: picked === null ? "local" : "remote",
        remoteRevId: picked,
      });
    }
  }
</script>

{#if conflict}
  <div class="card" role="region" aria-label={t("存档同步冲突")}>
    <div class="title">
      {#if conflict.kind === "localVsRemote"}
        {t("「{0}」在多台设备上都有新进度", formatSetName(conflict.setName))}
      {:else}
        {t("「{0}」在多台远端设备上产生了分歧", formatSetName(conflict.setName))}
      {/if}
    </div>
    <p class="desc">
      {#if conflict.kind === "localVsRemote"}
        {t(
          oneOnly
            ? "被覆盖的存档会先自动备份。"
            : many
              ? "被覆盖的存档会先自动备份，你可以选择一份，或全部保留为独立存档集。"
              : "被覆盖的存档会先自动备份，你可以选择任一方或保留两份。",
        )}
      {:else}
        {t("本机存档已落后，请从以下远端设备的存档中选择一份，或全部保留为独立存档集。")}
      {/if}
    </p>

    {#snippet row(revId: string | null, name: string, branch: { updatedAt: number; fileCount?: number; totalBytes?: number })}
      {@const details = [formatSaveTime(branch.updatedAt),
        branch.fileCount == null ? "" : t("{0} 个文件", branch.fileCount),
        branch.totalBytes == null ? "" : storageSize(branch.totalBytes)].filter(Boolean).join(" · ")}
      {#if many}
        <label class="branch pick">
          <input type="radio" name="save-side" checked={picked === revId} disabled={busy} onchange={() => (picked = revId)} />
          <span class="b-name">{name}</span>
          <span class="b-time">{details}</span>
        </label>
      {:else}
        <div class="branch">
          <span class="b-name">{name}</span>
          <span class="b-time">{details}</span>
        </div>
      {/if}
    {/snippet}

    <div class="branches" role={many ? "radiogroup" : undefined} aria-label={many ? t("存档") : undefined}>
      {#if conflict.local}
        {@render row(null, t("本机存档"), conflict.local)}
      {/if}
      {#each conflict.remoteBranches as branch (branch.revId)}
        {@render row(branch.revId, t("{0} 的存档", branchName(branch)), branch)}
      {/each}
    </div>

    {#if error}
      <div class="err">{error}</div>
    {/if}

    {#if many}
      <div class="acts">
        <button class="btn primary" disabled={busy} onclick={usePicked}>
          {forLaunch ? t("使用所选存档启动") : t("使用所选存档")}
        </button>
        <button class="btn quiet" disabled={busy} onclick={keepAll}>{t("全部保留")}</button>
        {#if onCancel}
          <button class="btn quiet" disabled={busy} onclick={onCancel}>{t("取消")}</button>
        {/if}
      </div>
    {:else if primaryRemote}
      {#if choosingKeepBoth}
        <div class="sub-ask">
          <div class="sub-label">
            {t("两份存档都会保留（另一份将另存为独立存档集）。接下来要使用哪份存档？")}
          </div>
          <div class="acts">
            <button
              class="btn primary"
              disabled={busy}
              onclick={() =>
                onResolveConflict?.({
                  choice: "keepBoth",
                  launchSide: "local",
                  remoteRevId: primaryRemote.revId,
                })}
            >
              {forLaunch ? t("使用本机存档启动") : t("当前保留本机存档")}
            </button>
            <button
              class="btn quiet"
              disabled={busy}
              onclick={() =>
                onResolveConflict?.({
                  choice: "keepBoth",
                  launchSide: "remote",
                  remoteRevId: primaryRemote.revId,
                })}
            >
              {forLaunch
                ? t("使用 {0} 的存档启动", primaryRemote.deviceName)
                : t("当前使用 {0} 的存档", primaryRemote.deviceName)}
            </button>
            <button
              class="btn quiet"
              disabled={busy}
              onclick={() => (choosingKeepBoth = false)}
            >
              {t("返回")}
            </button>
          </div>
        </div>
      {:else}
        <div class="acts">
          <button
            class="btn primary"
            disabled={busy}
            onclick={() => onResolveConflict?.({ choice: "keepLocal" })}
          >
            {forLaunch ? t("使用本机存档启动") : t("使用本机存档")}
          </button>
          <button
            class="btn quiet"
            disabled={busy}
            onclick={() =>
              onResolveConflict?.({ choice: "useRemote", revId: primaryRemote.revId })}
          >
            {oneOnly
              ? t("使用服务器存档启动")
              : forLaunch
                ? t("使用 {0} 的存档启动", primaryRemote.deviceName)
                : t("使用 {0} 的存档", primaryRemote.deviceName)}
          </button>
          {#if !oneOnly}
            <button
              class="btn quiet"
              disabled={busy}
              onclick={() => (choosingKeepBoth = true)}
            >
              {t("保留两份")}
            </button>
          {/if}
          {#if onCancel}
            <button class="btn quiet" disabled={busy} onclick={onCancel}>{t("取消")}</button>
          {/if}
        </div>
      {/if}
    {/if}
  </div>
{:else if compat}
  <div class="card" role="region" aria-label={t("主程序版本不同")}>
    <div class="title">
      {t("{0} 上的主程序版本与本机不同", compat.remoteDeviceName)}
    </div>
    <p class="desc">
      {compat.isActive ? t("直接同步前会备份本机存档。") : t("此存档集未启用。")}
    </p>
    {#if error}
      <div class="err">{error}</div>
    {/if}
    <div class="acts">
      <button
        class="btn primary"
        disabled={busy}
        onclick={() => onResolveCompat?.({ choice: "acceptIntoSet" })}
      >
        {forLaunch ? t("直接同步并启动") : compat.isActive ? t("直接同步到当前存档集") : t("同步到对应存档集")}
      </button>
      <button
        class="btn quiet"
        disabled={busy}
        onclick={() => onResolveCompat?.({ choice: "forkRemote" })}
      >
        {forLaunch ? t("另存为新存档集并启动") : t("另存为新存档集")}
      </button>
      {#if onCancel}
        <button class="btn quiet" disabled={busy} onclick={onCancel}>{t("取消")}</button>
      {/if}
    </div>
  </div>
{/if}

<style>
  .card {
    width: 100%;
    max-width: 460px;
    margin-top: 14px;
    padding: 16px;
    border-radius: 12px;
    background: var(--pop);
    border: 1px solid var(--line);
    text-align: left;
    display: flex;
    flex-direction: column;
    gap: 12px;
    box-sizing: border-box;
  }
  .title {
    font-size: 14px;
    font-weight: 600;
    color: var(--fg);
  }
  .desc {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.5;
    color: var(--fg2);
  }
  .branches {
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--line);
    max-height: 40vh;
    overflow-y: auto;
  }
  .branch {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 4px 12px;
    padding: 8px 0;
    border-bottom: 1px solid var(--line);
    font-size: 13px;
  }
  .pick {
    cursor: pointer;
  }
  .pick input {
    flex: none;
    width: 16px;
    height: 16px;
    margin: 0 0 0 2px;
    accent-color: var(--accent);
  }
  :global(:root[data-device="phone"]) .pick {
    min-height: 44px;
  }
  .b-name {
    flex: 1 1 9rem;
    min-width: 0;
    overflow-wrap: anywhere;
    font-weight: 500;
    color: var(--fg);
  }
  .b-time {
    text-align: end;
    overflow-wrap: anywhere;
    font-size: 12px;
    color: var(--fg3);
    font-variant-numeric: tabular-nums;
  }
  .sub-ask {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .sub-label {
    font-size: 12.5px;
    color: var(--fg2);
    line-height: 1.45;
  }
  .err {
    font-size: 12px;
    color: var(--danger);
  }
  .acts {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .btn {
    box-sizing: border-box;
    max-width: 100%;
    min-height: var(--action-height);
    padding: 5px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    line-height: 1.25;
    text-align: center;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    overflow-wrap: anywhere;
  }
  :global(:root[data-device="phone"]) .btn {
    min-height: var(--action-height-lg);
    border-radius: var(--radius-pill);
    font-size: var(--text-lead);
  }
</style>
