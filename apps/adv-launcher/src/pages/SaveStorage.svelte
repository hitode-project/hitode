<script lang="ts">
  import { onMount } from "svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { storageSize } from "../lib/storage";
  import {
    createBackup,
    exportSavesBatch,
    getPendingTransactions,
    recoverPendingTransaction,
    saveOverview,
    type PendingTransaction,
    type RecoveryAction,
  } from "../lib/saves.svelte";

  let loading = $state(true);
  let busy = $state(false);
  let error = $state("");
  let status = $state("");
  let pendingTxs = $state<PendingTransaction[]>([]);
  let selected = $state<Record<string, boolean>>({});
  /// A destructive action waiting for the player's explicit confirmation.
  let pendingConfirm = $state<{ text: string; label: string; act: () => Promise<void> } | null>(null);

  const selectedIds = $derived(
    saveOverview.games.filter((g) => selected[g.gameId]).map((g) => g.gameId),
  );
  const allSelected = $derived(
    saveOverview.games.length > 0 && selectedIds.length === saveOverview.games.length,
  );

  async function refresh() {
    error = "";
    try {
      const [, txs] = await Promise.all([saveOverview.refresh(), getPendingTransactions(null)]);
      pendingTxs = txs;
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    void refresh();
  });

  function toggleAll(checked: boolean) {
    const next: Record<string, boolean> = {};
    for (const g of saveOverview.games) next[g.gameId] = checked;
    selected = next;
  }

  function gameTitle(gameId: string): string {
    return library.get(gameId)?.title ?? library.record(gameId)?.title ?? gameId;
  }

  async function reimportOrphan(gameId: string) {
    await run(async () => {
      const restored = await library.reimportRecord(gameId);
      if (restored) {
        library.focus = restored.id;
        nav.home("all");
      }
    });
  }

  async function run(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    error = "";
    status = "";
    try {
      await work();
      await refresh();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function batchBackup() {
    if (!selectedIds.length) return;
    const ids = [...selectedIds];
    await run(async () => {
      for (const id of ids) {
        await createBackup(id, null, false);
      }
      status = t("已为 {0} 个游戏创建备份", ids.length);
    });
  }

  async function batchExport(rawZip: boolean) {
    if (!selectedIds.length) return;
    const ids = [...selectedIds];
    let failed: string[] = [];
    await run(async () => {
      const outcome = await exportSavesBatch(ids, rawZip);
      if (!outcome) return;
      status = t("已导出 {0} 个游戏", outcome.count);
      failed = outcome.failed;
    });
    // `run` clears the error while refreshing, so report partial failures after it.
    if (failed.length) error = t("{0} 个游戏导出失败：{1}", failed.length, failed.join("；"));
  }

  function pruneAll() {
    pendingConfirm = {
      text: t("清理所有游戏多余的自动备份？手动备份和已锁定的备份会保留。"),
      label: t("清理"),
      act: () =>
        run(async () => {
          const report = await saveOverview.prune(null);
          status = report.removedRevisions > 0
            ? t("已清理 {0} 条旧备份", report.removedRevisions)
            : t("没有可清理的旧备份");
        }),
    };
  }

  function deleteOrphans(gameId: string | null) {
    pendingConfirm = {
      text: gameId
        ? t("删除「{0}」的全部存档集和备份？此操作无法撤销。", gameTitle(gameId))
        : t("删除所有未关联游戏的存档集和备份？此操作无法撤销。"),
      label: t("删除"),
      act: () =>
        run(async () => {
          await saveOverview.deleteOrphans(gameId);
          status = t("已删除");
        }),
    };
  }

  async function confirmPending() {
    const ask = pendingConfirm;
    pendingConfirm = null;
    if (ask) await ask.act();
  }

  async function recoverTx(gameId: string, action: RecoveryAction) {
    await run(async () => {
      await recoverPendingTransaction(gameId, action);
      status = t("已恢复");
    });
  }
</script>

{#if device.phone}<PhoneSettingsHeader />{/if}
<main class="scroll wrap">
  <div class="page">
    {#if !device.phone}
      <button class="quiet back" onclick={() => { if (!nav.requestBack()) nav.back(); }}>
        <Icon name="chevron-left" size={15} />
        {t("返回")}
      </button>
    {/if}

    <div class="head">
      <h1>{t("管理存档")}</h1>
      {#if !loading}
        <span class="sub tabular">{storageSize(saveOverview.totalBytes)}</span>
      {/if}
    </div>

    {#if error}<p class="alert" role="alert">{error}</p>{/if}
    {#if status}<p class="status" role="status">{status}</p>{/if}
    {#if pendingConfirm}
      <div class="notice tx-row" role="alertdialog">
        <div class="tx-info"><strong>{pendingConfirm.text}</strong></div>
        <div class="tx-acts">
          <button class="primary sm destructive-button" disabled={busy} onclick={() => void confirmPending()}>
            {pendingConfirm.label}
          </button>
          <button class="quiet sm" onclick={() => (pendingConfirm = null)}>{t("取消")}</button>
        </div>
      </div>
    {/if}

    {#if pendingTxs.length}
      <div class="tx-list">
        {#each pendingTxs as tx (tx.txId)}
          <div class="notice tx-row" role="alert">
            <div class="tx-info">
              <strong>{gameTitle(tx.gameId)}</strong>
              <span>{t("上次存档切换未完成")}</span>
            </div>
            <div class="tx-acts">
              <button class="primary sm" disabled={busy} onclick={() => void recoverTx(tx.gameId, "rollback")}>
                {t("回滚原存档")}
              </button>
              <button class="quiet sm" disabled={busy} onclick={() => void recoverTx(tx.gameId, "retry")}>
                {t("继续完成")}
              </button>
            </div>
          </div>
        {/each}
      </div>
    {/if}

    {#if loading}
      <p class="sub">{t("正在处理…")}</p>
    {:else}
      <div class="toolbar">
        <label class="sel-all">
          <input
            type="checkbox"
            checked={allSelected}
            disabled={saveOverview.games.length === 0}
            onchange={(e) => toggleAll(e.currentTarget.checked)}
          />
          <span>{selectedIds.length ? t("已选 {0} 项", selectedIds.length) : t("全选")}</span>
        </label>
        <div class="batch-acts">
          <button class="secondary sm" disabled={busy || !selectedIds.length} onclick={() => void batchBackup()}>
            {t("批量备份")}
          </button>
          <button class="primary sm" disabled={busy || !selectedIds.length} onclick={() => void batchExport(false)}>
            {t("批量导出…")}
          </button>
          <button class="quiet sm" disabled={busy} onclick={() => pruneAll()}>
            {t("清理旧备份")}
          </button>
        </div>
      </div>

      <section class="sec">
        <div class="rows">
          {#each saveOverview.games as row (row.gameId)}
            {@const game = library.get(row.gameId)}
            <div class="row">
              <label class="pick">
                <input
                  type="checkbox"
                  checked={!!selected[row.gameId]}
                  onchange={(e) => {
                    selected = { ...selected, [row.gameId]: e.currentTarget.checked };
                  }}
                />
                {#if game}
                  <Cover {game} style="width: 32px; flex: 0 0 auto; border-radius: 4px" />
                {/if}
                <div class="info">
                  <div class="title ellipsis" lang="ja">{game?.title ?? row.gameId}</div>
                  <div class="sub tabular">
                    {t("{0} 个存档集 · {1} 份备份", row.setCount, row.backupCount)}{#if row.bytes > 0} · {storageSize(row.bytes)}{/if}
                  </div>
                </div>
              </label>
              <button
                class="quiet sm"
                onclick={() => nav.go({ name: "game-saves", gameId: row.gameId })}
              >
                {t("打开")}
              </button>
            </div>
          {/each}
        </div>
      </section>

      {#if saveOverview.orphans.length}
        <section class="sec orphan-sec">
          <div class="sec-head">
            <h2>{t("未关联备份")}</h2>
            <button class="quiet sm danger-text" disabled={busy} onclick={() => deleteOrphans(null)}>
              {t("全部删除")}
            </button>
          </div>
          <div class="rows">
            {#each saveOverview.orphans as orphan (orphan.gameId)}
              {@const record = library.record(orphan.gameId)}
              <div class="row">
                <div class="orphan-lead">
                  {#if record}
                    <Cover game={record} style="width: 32px; flex: 0 0 auto; border-radius: 4px" />
                  {/if}
                  <div class="info">
                    {#if record}
                      <div class="title ellipsis" lang="ja">{record.title}</div>
                    {:else}
                      <div class="mono ellipsis">{orphan.gameId}</div>
                    {/if}
                    <div class="sub tabular">
                      {t("{0} 个存档集 · {1} 份备份", orphan.setCount, orphan.backupCount)} · {storageSize(orphan.bytes)}
                    </div>
                  </div>
                </div>
                <div class="row-acts">
                  {#if record}
                    <button
                      class="quiet sm"
                      disabled={busy || library.relocating !== null}
                      onclick={() => void reimportOrphan(orphan.gameId)}
                    >
                      {t("重新导入…")}
                    </button>
                  {/if}
                  <button
                    class="quiet sm danger-text"
                    disabled={busy}
                    onclick={() => deleteOrphans(orphan.gameId)}
                  >
                    {t("删除")}
                  </button>
                </div>
              </div>
            {/each}
          </div>
        </section>
      {/if}
    {/if}
  </div>
</main>

<style>
  .destructive-button {
    background: var(--danger);
  }
  :global(:root[data-theme="dark"]) .destructive-button {
    color: var(--bg);
  }
  .wrap {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
  }
  .page {
    box-sizing: border-box;
    max-width: 640px;
    margin: 0 auto;
    padding: 36px 32px calc(56px + var(--safe-bottom));
    display: flex;
    flex-direction: column;
    gap: 18px;
  }
  :global(:root[data-device="phone"]) .page {
    padding: 8px calc(20px + var(--safe-right)) calc(32px + var(--safe-bottom)) calc(20px + var(--safe-left));
  }
  .back {
    align-self: flex-start;
    margin: 0 0 -6px -8px;
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
  }
  h1 {
    margin: 0;
    font-size: 26px;
    line-height: 1.25;
    font-weight: 600;
    letter-spacing: -0.01em;
  }
  h2 {
    margin: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
  }
  .sub {
    font-size: 12px;
    color: var(--fg3);
  }
  .tabular {
    font-variant-numeric: tabular-nums;
  }
  .alert,
  .status {
    margin: 0;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    font-size: 13px;
  }
  .alert {
    color: var(--danger);
  }
  .status {
    color: var(--fg2);
  }
  .tx-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .tx-row {
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 10px;
  }
  .tx-info {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .tx-info span {
    font-size: 12px;
    color: var(--fg2);
  }
  .tx-acts {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding-bottom: 12px;
    border-bottom: 1px solid var(--line);
    font-size: 13px;
  }
  .sel-all {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    cursor: pointer;
  }
  .batch-acts {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .sec {
    display: flex;
    flex-direction: column;
  }
  .orphan-sec {
    padding-top: 8px;
  }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 4px;
  }
  .rows {
    display: flex;
    flex-direction: column;
  }
  .row {
    min-height: 58px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 6px 0;
    border-bottom: 1px solid var(--line);
  }
  .pick {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
    flex: 1;
    cursor: pointer;
  }
  .orphan-lead {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
    flex: 1;
  }
  .row-acts {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: 0 0 auto;
  }
  .info {
    min-width: 0;
    flex: 1;
  }
  .title {
    font-size: 14px;
    font-weight: 500;
    color: var(--fg);
  }
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .primary.sm,
  .secondary.sm {
    height: 30px;
    padding: 0 12px;
    border-radius: 15px;
    font-size: 12px;
    white-space: nowrap;
  }
  .quiet.sm {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    box-sizing: border-box;
    height: 28px;
    padding: 0 10px;
    font-size: 12px;
    white-space: nowrap;
  }
  .danger-text {
    color: var(--danger);
  }
</style>
