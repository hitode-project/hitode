<script lang="ts">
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
    /** The other side holds one save set, so both cannot be kept. */
    oneOnly?: boolean;
    busy?: boolean;
    error?: string;
    onResolveConflict?: (resolution: ConflictResolution) => void | Promise<void>;
    onResolveCompat?: (resolution: CompatResolution) => void | Promise<void>;
    onCancel?: () => void;
  } = $props();

  let choosingKeepBoth = $state(false);
  let selectedRemoteId = $state<string | null>(null);

  $effect(() => {
    void conflict;
    void compat;
    choosingKeepBoth = false;
    selectedRemoteId = conflict?.remoteBranches[0]?.revId ?? null;
  });

  const primaryRemote = $derived(
    conflict?.remoteBranches.find((b) => b.revId === selectedRemoteId) ??
      conflict?.remoteBranches[0] ??
      null,
  );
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
        {t(oneOnly ? "被覆盖的存档会先自动备份。" : "被覆盖的存档会先自动备份，你可以选择任一方或保留两份。")}
      {:else}
        {t("本机存档已落后，请从以下远端设备的存档中选择一份，或全部保留为独立存档集。")}
      {/if}
    </p>

    <div class="branches">
      {#if conflict.kind === "localVsRemote" && conflict.local}
        <div class="branch">
          <span class="b-name">{t("本机存档")}</span>
          <span class="b-time">{formatSaveTime(conflict.local.updatedAt)}</span>
        </div>
      {/if}
      {#each conflict.remoteBranches as branch (branch.revId)}
        <div class="branch">
          <span class="b-name">{t("{0} 的存档", branch.deviceName)}</span>
          <span class="b-time">{formatSaveTime(branch.updatedAt)}</span>
        </div>
      {/each}
    </div>

    {#if error}
      <div class="err">{error}</div>
    {/if}

    {#if conflict.kind === "localVsRemote"}
      {#if choosingKeepBoth && primaryRemote}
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
          {#each conflict.remoteBranches as branch (branch.revId)}
            <button
              class="btn quiet"
              disabled={busy}
              onclick={() =>
                onResolveConflict?.({ choice: "useRemote", revId: branch.revId })}
            >
              {forLaunch
                ? t("使用 {0} 的存档启动", branch.deviceName)
                : t("使用 {0} 的存档", branch.deviceName)}
            </button>
          {/each}
          {#if primaryRemote && !oneOnly}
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
    {:else}
      <!-- RemoteDivergence: NEVER offer KeepLocal (would roll back peers). -->
      <div class="acts">
        {#each conflict.remoteBranches as branch, i (branch.revId)}
          <button
            class="btn"
            class:primary={i === 0}
            class:quiet={i > 0}
            disabled={busy}
            onclick={() =>
              onResolveConflict?.({ choice: "useRemote", revId: branch.revId })}
          >
            {forLaunch
              ? t("使用 {0} 的存档启动", branch.deviceName)
              : t("使用 {0} 的存档", branch.deviceName)}
          </button>
        {/each}
        {#if primaryRemote}
          <button
            class="btn quiet"
            disabled={busy}
            onclick={() =>
              onResolveConflict?.({
                choice: "keepAllRemote",
                launchRevId: primaryRemote.revId,
              })}
          >
            {forLaunch
              ? t("全部保留并使用 {0} 的存档启动", primaryRemote.deviceName)
              : t("全部保留为独立存档集")}
          </button>
        {/if}
        {#if onCancel}
          <button class="btn quiet" disabled={busy} onclick={onCancel}>{t("取消")}</button>
        {/if}
      </div>
    {/if}
  </div>
{:else if compat}
  <div class="card" role="region" aria-label={t("主程序版本不同")}>
    <div class="title">
      {t("{0} 上的主程序版本与本机不同", compat.remoteDeviceName)}
    </div>
    <p class="desc">
      {t("不同版本的存档格式可能不兼容。建议将远端存档另存为独立存档集，以免覆盖本机进度。")}
    </p>
    {#if error}
      <div class="err">{error}</div>
    {/if}
    <div class="acts">
      <button
        class="btn primary"
        disabled={busy}
        onclick={() => onResolveCompat?.({ choice: "forkRemote" })}
      >
        {forLaunch ? t("另存为新存档集并启动") : t("另存为新存档集")}
      </button>
      <button
        class="btn quiet"
        disabled={busy}
        onclick={() => onResolveCompat?.({ choice: "acceptIntoSet" })}
      >
        {forLaunch ? t("仍覆盖并启动") : t("仍覆盖到当前存档集")}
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
  }
  .branch {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 0;
    border-bottom: 1px solid var(--line);
    font-size: 13px;
  }
  .b-name {
    font-weight: 500;
    color: var(--fg);
  }
  .b-time {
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
    height: 34px;
    padding: 0 14px;
    border-radius: 17px;
    font-size: 13px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    white-space: nowrap;
  }
  :global(:root[data-device="phone"]) .btn {
    height: 38px;
    border-radius: 19px;
    font-size: 14px;
  }
</style>
