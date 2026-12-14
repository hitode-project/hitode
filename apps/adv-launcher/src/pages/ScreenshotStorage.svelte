<script lang="ts">
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { gameStorage, type ScreenshotFolder } from "../lib/game-storage.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { storageSize } from "../lib/storage";

  /**
   * Settings › Storage › Screenshots (HOST-SES-14). Lists each game's
   * screenshot folder alongside screenshots left by removed games, letting
   * the player open a folder in the system file manager or delete it.
   */
  let loading = $state(true);
  let busy = $state(false);
  let problem = $state("");
  let dialog: HTMLDialogElement;
  let dialogOpen = $state(false);
  let operation = $state<"one" | "orphans" | "all" | "open">("one");
  let activeFolder = $state<ScreenshotFolder | null>(null);
  let previewLabel = $state("");

  const linkedFolders = $derived(
    gameStorage.screenshots.flatMap((folder) => {
      const game = library.get(folder.gameId);
      return game ? [{ folder, game }] : [];
    }),
  );
  const orphanFolders = $derived(gameStorage.orphanScreenshots);
  const orphanCount = $derived(orphanFolders.reduce((sum, folder) => sum + folder.count, 0));

  $effect(() => {
    let current = true;
    loading = true;
    problem = "";
    void gameStorage
      .refresh()
      .catch((error) => {
        if (current) problem = String(error);
      })
      .finally(() => {
        if (current) loading = false;
      });
    return () => {
      current = false;
    };
  });

  $effect(() => {
    if (busy || dialogOpen) {
      return nav.onBack(() => {
        if (!busy && dialogOpen) dialog.close();
        return true;
      });
    }
  });

  async function run(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    problem = "";
    try {
      await work();
    } catch (error) {
      problem = String(error);
    } finally {
      busy = false;
    }
  }

  function openDialog(next: typeof operation, folder: ScreenshotFolder | null = null, label = "") {
    operation = next;
    activeFolder = folder;
    previewLabel = label;
    dialog.showModal();
    dialogOpen = true;
  }

  function reveal(gameId: string | null, label: string) {
    if (preview) openDialog("open", null, label);
    else void run(() => gameStorage.revealScreenshots(gameId));
  }

  function confirmAction() {
    if (operation === "one" && activeFolder) {
      const target = activeFolder;
      void run(async () => {
        await gameStorage.deleteScreenshots(target.gameId);
        dialog.close();
      });
    } else if (operation === "orphans") {
      void run(async () => {
        await gameStorage.deleteOrphanScreenshots();
        dialog.close();
      });
    } else if (operation === "all") {
      void run(async () => {
        await gameStorage.deleteAllScreenshots();
        dialog.close();
      });
    }
  }
</script>

{#if device.phone}<PhoneSettingsHeader />{/if}
<main class="scroll">
  <div class="page">
    {#if !device.phone}
      <button class="quiet back" onclick={() => { if (!nav.requestBack()) nav.back(); }}>
        <Icon name="chevron-left" size={15} />{t("返回")}
      </button>
    {/if}
    <h1>{t("截图管理")}</h1>
    {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
    {#if busy || loading}
      <p role="status" class="sub">{t(busy ? "正在处理…" : "正在读取文件夹…")}</p>
    {/if}

    {#if !loading}
      <div class="summary">
        <strong>{storageSize(gameStorage.screenshotBytes)}</strong>
        <span>
          {gameStorage.screenshotCount > 0
            ? t("共 {0} 张截图", gameStorage.screenshotCount)
            : t("无截图")}
        </span>
      </div>

      <div class="actions">
        <button class="secondary" disabled={busy} onclick={() => reveal(null, t("截图"))}>
          {t("打开截图文件夹")}
        </button>
        {#if gameStorage.screenshots.length > 0}
          <button class="quiet destructive" disabled={busy} onclick={() => openDialog("all")}>
            {t("全部删除")}
          </button>
        {/if}
      </div>

      {#if orphanFolders.length > 0}
        <section class="orphans">
          <div class="orphans-head">
            <div>
              <strong>{t("未关联游戏")} · {storageSize(gameStorage.orphanScreenshotBytes)}</strong>
              <p class="sub">{t("这些截图所属的游戏已移出游戏库，可安全释放。")}</p>
            </div>
            <button
              class="primary destructive-button"
              disabled={busy}
              onclick={() => openDialog("orphans")}
            >
              {t("全部清理")}
            </button>
          </div>
          {#each orphanFolders as folder (folder.gameId)}
            <div class="row">
              <div class="info">
                <strong>{t("已移出游戏库的游戏")}</strong>
                <span class="sub">{t("{0} 张", folder.count)}</span>
              </div>
              <span class="size">{storageSize(folder.bytes)}</span>
              <button
                class="quiet"
                disabled={busy}
                onclick={() => reveal(folder.gameId, t("已移出游戏库的游戏"))}
              >
                {t("打开")}
              </button>
              <button
                class="quiet destructive"
                disabled={busy}
                onclick={() => openDialog("one", folder)}
              >
                {t("删除")}
              </button>
            </div>
          {/each}
        </section>
      {/if}

      {#if linkedFolders.length > 0}
        <section class="list">
          {#each linkedFolders as { folder, game } (folder.gameId)}
            <div class="row">
              <Cover {game} style="width: 44px; flex: none; border-radius: 5px" />
              <div class="info">
                <strong lang="ja">{game.title}</strong>
                <span class="sub">{t("{0} 张", folder.count)}</span>
              </div>
              <span class="size">{storageSize(folder.bytes)}</span>
              <button
                class="quiet"
                disabled={busy}
                onclick={() => reveal(folder.gameId, game.title)}
              >
                {t("打开")}
              </button>
              <button
                class="quiet destructive"
                disabled={busy}
                onclick={() => openDialog("one", folder, game.title)}
              >
                {t("删除")}
              </button>
            </div>
          {/each}
        </section>
      {:else if orphanFolders.length === 0}
        <p class="sub empty">{t("无截图")}</p>
      {/if}
    {/if}
  </div>
</main>

<dialog
  bind:this={dialog}
  onclose={() => { dialogOpen = false; }}
  aria-labelledby="shot-dialog-title"
  oncancel={(e) => { if (busy) e.preventDefault(); }}
>
  <h2 id="shot-dialog-title">
    {t(
      operation === "all"
        ? "删除全部截图"
        : operation === "orphans"
          ? "清理未关联截图"
          : operation === "open"
            ? "打开截图文件夹"
            : "删除截图",
    )}
  </h2>
  {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
  {#if busy}<p role="status" class="sub">{t("正在处理…")}</p>{/if}
  {#if operation === "one" && activeFolder}
    {#if previewLabel}<p class="sub" lang="ja">{previewLabel}</p>{/if}
    <p>{t("将删除这 {0} 张截图（{1}）。", activeFolder.count, storageSize(activeFolder.bytes))}</p>
    <div class="actions">
      <button class="secondary" data-pad-default disabled={busy} onclick={() => dialog.close()}>
        {t("取消")}
      </button>
      <button class="primary destructive-button" disabled={busy} onclick={confirmAction}>
        {t("删除")}
      </button>
    </div>
  {:else if operation === "orphans"}
    <p>
      {t(
        "将删除未关联游戏的 {0} 张截图，共释放 {1}。",
        orphanCount,
        storageSize(gameStorage.orphanScreenshotBytes),
      )}
    </p>
    <div class="actions">
      <button class="secondary" data-pad-default disabled={busy} onclick={() => dialog.close()}>
        {t("取消")}
      </button>
      <button class="primary destructive-button" disabled={busy} onclick={confirmAction}>
        {t("全部清理")}
      </button>
    </div>
  {:else if operation === "all"}
    <p>
      {t(
        "将删除所有游戏的 {0} 张截图，共释放 {1}。",
        gameStorage.screenshotCount,
        storageSize(gameStorage.screenshotBytes),
      )}
    </p>
    <div class="actions">
      <button class="secondary" data-pad-default disabled={busy} onclick={() => dialog.close()}>
        {t("取消")}
      </button>
      <button class="primary destructive-button" disabled={busy} onclick={confirmAction}>
        {t("全部删除")}
      </button>
    </div>
  {:else}
    <p class="mono">{previewLabel}</p>
    <div class="actions">
      <button class="secondary" data-pad-default disabled={busy} onclick={() => dialog.close()}>
        {t("关闭")}
      </button>
    </div>
  {/if}
</dialog>

<style>
  main { flex: 1 1 0; min-height: 0; overflow: auto; }
  .page { box-sizing: border-box; max-width: 640px; margin: 0 auto; padding: 36px 32px 56px; }
  h1 { margin: 0 0 20px; font-size: 26px; line-height: 1.25; font-weight: 600; letter-spacing: -0.01em; }
  h2 { margin: 0; font-size: 17px; }
  .back { display: inline-flex; align-items: center; gap: 4px; margin: 0 0 10px -8px; }
  .summary, .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 10px; }
  .sub, .summary span { color: var(--fg3); font-size: 13px; }
  .summary { align-items: baseline; margin-bottom: 14px; }
  .summary strong { font-size: 24px; font-variant-numeric: tabular-nums; }
  .actions { margin-bottom: 20px; }
  .orphans { margin-bottom: 20px; padding: 14px 16px; border-radius: 12px; background: var(--field); }
  .orphans-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; margin-bottom: 8px; }
  .orphans-head p { margin: 4px 0 0; }
  .list { display: flex; flex-direction: column; }
  .row { display: flex; align-items: center; gap: 12px; padding: 10px 0; border-top: 1px solid var(--line); }
  .row button { flex: 0 0 auto; white-space: nowrap; }
  .info { flex: 1; min-width: 0; display: grid; gap: 2px; overflow-wrap: anywhere; }
  .size { white-space: nowrap; font-variant-numeric: tabular-nums; color: var(--fg3); font-size: 13px; }
  .empty { margin-top: 8px; }
  .destructive { color: var(--danger); }
  .destructive-button { background: var(--danger); }
  :global(:root[data-theme="dark"]) .destructive-button { color: var(--bg); }
  dialog { box-sizing: border-box; color: var(--fg); background: var(--pop); border: 1px solid var(--line); border-radius: 16px; box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08); padding: 22px 24px 20px; width: min(440px, calc(100% - 32px)); }
  dialog::backdrop { background: rgba(0, 0, 0, 0.42); }
  dialog .actions { justify-content: flex-end; margin: 16px 0 0; }
  :global(:root[data-device="phone"]) .page { padding: 8px calc(20px + var(--safe-right)) calc(32px + var(--safe-bottom)) calc(20px + var(--safe-left)); }
</style>
