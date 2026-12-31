<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import ActionConfirmation, { type Confirmation } from "../components/ActionConfirmation.svelte";
  import { unfold } from "../lib/transitions";
  import CloudPanel from "../components/CloudPanel.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { onMount, tick } from "svelte";
  import Cover from "../components/Cover.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { storageSize } from "../lib/storage";
  import {
    createBackup,
    pickBatchImports, previewBatchImports, executeBatchImports, type BatchImportPreview,
    exportSavesBatch,
    getPendingTransactions,
    recoverPendingTransaction,
    saveOverview,
    type PendingTransaction,
    type RecoveryAction,
  } from "../lib/saves.svelte";
  import { textLang } from "../lib/text-lang";

  let loading = $state(true);
  let busy = $state(false);
  let error = $state("");
  let status = $state("");
  let pendingTxs = $state<PendingTransaction[]>([]);
  let selected = $state<Record<string, boolean>>({});
  let query = $state("");
  /// A destructive action waiting for the player's explicit confirmation.
  let pendingConfirm = $state<Confirmation | null>(null);

  const visibleGames = $derived.by(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return saveOverview.games;
    return saveOverview.games.filter((g) => gameTitle(g.gameId).toLowerCase().includes(needle));
  });
  const selectedIds = $derived(
    saveOverview.games.filter((g) => selected[g.gameId]).map((g) => g.gameId),
  );
  const allSelected = $derived(
    visibleGames.length > 0 && visibleGames.every((g) => selected[g.gameId]),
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
    const next: Record<string, boolean> = { ...selected };
    for (const g of visibleGames) next[g.gameId] = checked;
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

  let preview = $state.raw<BatchImportPreview>();
  let targets = $state<string[]>([]);
  let overwriteExisting = $state(false);
  let importButton = $state<HTMLButtonElement>();
  const localGames = $derived(library.games.filter(g => !g.setup && !g.offline));
  const imports = $derived((preview?.items ?? []).flatMap(({ path }, index) => {
    const gameId = targets[index];
    return gameId && localGames.some(g => g.id === gameId) ? [{ path, gameId }] : [];
  }));

  async function pickPackages() {
    await run(async () => {
      const paths = await pickBatchImports();
      if (!paths.length) return;
      overwriteExisting = false;
      preview = await previewBatchImports(paths);
      targets = preview.items.map(item => localGames.find(g => g.id === item.matchedGameId)?.id ?? "");
    });
  }

  async function closePreview() {
    preview = undefined;
    targets = [];
    overwriteExisting = false;
    await tick();
    revealControl(importButton);
  }

  async function importPackages() {
    if (!imports.length) return;
    let failed: string[] = [];
    await run(async () => {
      const result = await executeBatchImports(imports, overwriteExisting);
      if (result.applied > 0 && result.keptAsSet > 0) {
        status = t("已直接应用 {0} 个，另存为新存档集 {1} 个", result.applied, result.keptAsSet);
      } else if (result.applied > 0) {
        status = t("已导入并应用 {0} 个存档", result.applied);
      } else {
        status = t("已导入 {0} 个存档集", result.imported);
      }
      failed = result.failed;
      preview = undefined;
    });
    if (failed.length) error = failed.join("\n");
    if (!preview) await closePreview();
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

  async function recoverTx(gameId: string, action: RecoveryAction) {
    await run(async () => {
      await recoverPendingTransaction(gameId, action);
      status = t("已恢复");
    });
  }
</script>

<Subpage title={t("管理存档")} grouped summary={loading ? "" : storageSize(saveOverview.totalBytes)}>
  {#if error}<p class="alert" role="alert">{error}</p>{/if}
  {#if status}<p class="status" role="status">{status}</p>{/if}
  {#if pendingConfirm}
    <ActionConfirmation request={pendingConfirm} {busy} onclose={() => (pendingConfirm = null)} />
  {/if}

  {#if pendingTxs.length}
    <div class="tx-list">
      {#each pendingTxs as tx (tx.txId)}
        <div class="notice tx-row" transition:unfold role="alert">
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
      <div class="toolbar-lead">
        <label class="sel-all">
          <input
            type="checkbox"
            checked={allSelected}
            disabled={visibleGames.length === 0}
            onchange={(e) => toggleAll(e.currentTarget.checked)}
          />
          <span>{selectedIds.length ? t("已选 {0} 项", selectedIds.length) : t("全选")}</span>
        </label>
        {#if saveOverview.games.length > 8}
          <input
            class="field filter-field"
            type="search"
            aria-label={t("搜索游戏")}
            placeholder={t("搜索游戏")}
            bind:value={query}
          />
        {/if}
      </div>
      <div class="batch-acts">
        <button class="secondary sm" disabled={busy || !selectedIds.length} onclick={() => void batchBackup()}>
          {t("批量备份")}
        </button>
        <button class="secondary sm" disabled={busy || !selectedIds.length} onclick={() => void batchExport(true)}>
          {t("批量导出 ZIP")}
        </button>
        <button class="primary sm" disabled={busy || !selectedIds.length} onclick={() => void batchExport(false)}>
          {t("批量导出 .htsave")}
        </button>
        <button class="quiet sm" disabled={busy || !!preview} bind:this={importButton} onclick={pickPackages}>
          {t("批量导入 .htsave…")}
        </button>
        <button class="quiet sm" disabled={busy} onclick={() => pruneAll()}>
          {t("清理旧备份")}
        </button>
      </div>
    </div>

    {#if preview}
      <CloudPanel title={t("批量导入 .htsave…")} focus="select, button" {busy} done={false}
        error="" notice="" onclose={closePreview}>
        <div class="preview-head">
          <span>{t("本机尚无存档的游戏会直接生效；已有存档的游戏默认另存为新存档集。")}</span>
          <span class="sub tabular">{imports.length} / {preview.items.length}</span>
        </div>
        <label class="overwrite-opt">
          <input type="checkbox" disabled={busy} bind:checked={overwriteExisting} />
          <span>{t("同时覆盖本机已有存档（覆盖前自动备份）")}</span>
        </label>
        <div class="package-list">
          {#each preview.items as item, i}
            <label class="package">
              <bdi>{item.path.split(/[\\/]/).pop()} · {item.packageGameTitle} · {item.setName}</bdi>
              <span>{t("{0} 个文件", item.fileCount)} · {storageSize(item.totalBytes)} ·
                {item.confidence === "high" ? t("作品标识匹配") : item.confidence === "medium" ? t("标题匹配") : t("无匹配")}</span>
              <select class="field" disabled={busy} bind:value={targets[i]}>
                <option value="">{t("跳过此文件")}</option>
                {#each localGames as game (game.id)}
                  <option value={game.id}>{game.title} — {displayWinPath(game.path)}</option>
                {/each}
              </select>
            </label>
          {/each}
        </div>
        {#each preview.failed as failure}<span class="alert" role="alert">{failure}</span>{/each}
        {#snippet actions()}
          <button class="primary" disabled={busy || !imports.length} onclick={importPackages}>{t("导入所选项（{0}）", imports.length)}</button>
        {/snippet}
      </CloudPanel>
    {/if}

    <section class="sec full-width">
      <div class="rows item-grid">
        {#each visibleGames as row (row.gameId)}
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
                <div class="title ellipsis" lang={textLang(game?.title ?? row.gameId)}>{game?.title ?? row.gameId}</div>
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
      <section class="sec orphan-sec full-width">
        <div class="sec-head">
          <h2>{t("未关联备份")}</h2>
          <button class="quiet sm danger-text" disabled={busy} onclick={() => deleteOrphans(null)}>
            {t("全部删除")}
          </button>
        </div>
        <div class="rows">
          {#each saveOverview.orphans as orphan (orphan.gameId)}
            {@const record = library.record(orphan.gameId)}
            <div class="row" transition:unfold>
              <div class="orphan-lead">
                {#if record}
                  <Cover game={record} style="width: 32px; flex: 0 0 auto; border-radius: 4px" />
                {/if}
                <div class="info">
                  {#if record}
                    <div class="title ellipsis" lang={textLang(record.title)}>{record.title}</div>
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
</Subpage>

<style>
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
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
  }
  .toolbar {
    position: sticky;
    top: 8px;
    z-index: 2;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding-bottom: 12px;
    border-bottom: 1px solid var(--line);
    font-size: var(--text-body);
  }
  .toolbar-lead {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    flex: 1 1 12rem;
    min-width: 0;
  }
  .filter-field {
    flex: 1 1 10rem;
    max-width: 18rem;
  }
  .sel-all {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    white-space: nowrap;
    cursor: pointer;
  }
  .preview-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-size: var(--text-body);
  }
  .overwrite-opt {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    font-size: var(--text-body);
    line-height: 1.4;
    cursor: pointer;
  }
  .overwrite-opt input {
    flex: 0 0 auto;
    margin: 2px 0 0;
  }
  .package-list {
    display: grid;
    gap: 4px;
    max-height: 44vh;
    overflow: auto;
    overscroll-behavior: contain;
    padding-inline-end: 4px;
  }
  .package { display: grid; gap: 6px; font-size: var(--text-body); border-top: 1px solid var(--line); padding: 10px 0; }
  .package:first-child { border-top: none; padding-top: 2px; }
  .package select { min-width: 0; width: 100%; min-height: max(36px, var(--control-height)); }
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
    min-height: var(--row-height);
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
  .orphan-sec .row { flex-wrap: wrap; }
  .orphan-lead {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
    flex: 1 1 12em;
    overflow-wrap: anywhere;
  }
  .row-acts {
    margin-left: auto;
    flex-wrap: wrap;
    max-width: 100%;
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
    min-height: var(--action-height-sm);
    height: auto;
    padding: 4px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--text-caption);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
  }
  .quiet.sm {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    box-sizing: border-box;
    min-height: var(--action-height-sm);
    height: auto;
    padding: 4px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--text-caption);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
  }
  .danger-text {
    color: var(--danger);
  }
</style>
