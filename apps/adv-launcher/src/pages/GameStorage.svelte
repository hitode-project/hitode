<script lang="ts">
  import { expand, unfold } from "../lib/transitions";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import NetworkGame from "../components/NetworkGame.svelte";
  import NetworkLimit from "../components/NetworkLimit.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { preview } from "../lib/bridge";
  import { storageSize } from "../lib/storage";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { androidStorage } from "../lib/android-access.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { network, networkError } from "../lib/network.svelte";
  import {
    gameStorage,
    type GameCopy,
    type GameLocation,
    type ImportedFile,
    type ScreenshotFolder,
  } from "../lib/game-storage.svelte";
  import type { Game } from "../lib/types";

  let { gameId }: { gameId: string | undefined } = $props();
  let expanded = $state<string | null>(null);
  let operation = $state<"delete" | "delete-file" | "delete-orphans" | "delete-shots" | "copy" | "copied" | "open">("open");
  let activeShots = $state<ScreenshotFolder>();
  let active = $state<GameCopy>();
  let activeFile = $state<ImportedFile>();
  let path = $state("");
  let dialog: HTMLDialogElement;
  let dialogOpen = $state(false);
  const game = $derived(gameId ? library.get(gameId) : undefined);
  const blocked = $derived(!!game && androidStorage.blocked(game.path, game.offline));
  let location = $state<GameLocation | null>(null);
  let loading = $state(true);
  let busy = $state(false);
  let clearingCache = $state(false);
  let problem = $state("");
  let exportedPath = $state<string | null>(null);
  const locationLabel = $derived(blocked ? "需要文件访问权限"
    : game?.offline === "disk" ? "所在磁盘未连接"
    : game?.offline ? location?.kind === "copy" ? "文件已移除" : "找不到文件夹"
    : location?.kind === "copy" ? "Hitode 内部副本" : location?.kind === "documents" ? "Hitode 文件夹" : "外部文件夹");
  // The listed copy follows downloads and freed space.
  const gameFolder = $derived(game?.offline ? null
    : gameStorage.folders.find((folder) => folder.id === location?.copy?.id) ?? location?.copy);
  const linkedFolders = $derived(gameStorage.folders.filter((folder) => gameStorage.linked(folder).length > 0));
  const linkedFiles = $derived(gameStorage.files.filter((file) => gameStorage.linkedFile(file).length > 0));
  const attachedFiles = $derived(game ? gameStorage.filesForGame(game.id) : []);
  const shots = $derived(game ? gameStorage.screenshotsOf(game.id) : null);
  const displayCopy = (folder: GameCopy) => preview ? folder.directory : "Hitode/imports/" + folder.id;
  const folderLabel = (folder: GameCopy, linked: Game[]) =>
    folder.name === folder.id && linked.length > 0
      ? linked.map((item) => item.title).join("、")
      : folder.name;
  const displayFile = (file: ImportedFile) => preview ? file.path : `Hitode/files/${file.id}/${file.name}`;
  const fileKindLabel = (file: ImportedFile) => file.kind === "disc" ? t("光盘镜像") : file.kind === "font" ? t("字体") : file.kind === "sound_bank" ? t("MIDI 音色库") : t("文件");

  $effect(() => {
    const id = gameId;
    void game?.path;
    void game?.offline;
    let current = true;
    loading = true;
    problem = "";
    location = null;
    const load = id
      ? Promise.all([gameStorage.location(id), gameStorage.refresh()]).then(([loc]) => loc)
      : gameStorage.refresh().then(() => null);
    void load.then((value) => {
      if (current) location = value ?? null;
    }).catch((error) => {
      if (current) problem = String(error);
    }).finally(() => {
      if (current) loading = false;
    });
    return () => { current = false; };
  });

  $effect(() => {
    if (busy || dialogOpen) {
      return nav.onBack(() => {
        if (!busy && dialogOpen) dialog.close();
        return true;
      });
    }
  });

  function show(next: typeof operation, target: string, folder?: GameCopy, file?: ImportedFile) {
    active = folder;
    activeFile = file;
    path = target;
    operation = next;
    dialog.showModal();
    dialogOpen = true;
  }

  async function run(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    problem = "";
    try {
      await work();
    } catch (error) {
      problem = networkError(error);
    } finally {
      busy = false;
    }
  }

  function reveal(label: string, folder?: GameCopy) {
    if (preview) show("open", label);
    else void run(() => gameStorage.reveal(gameId ?? null, folder));
  }

  function exportCopy(folder: GameCopy) {
    if (preview) {
      exportedPath = "~/Downloads/" + folder.id;
      show("copy", exportedPath, folder);
    } else {
      void run(async () => {
        const exported = await gameStorage.export(folder);
        if (!exported) return;
        exportedPath = exported.path;
        show("copied", exported.label, folder);
      });
    }
  }

  function deleteCopy(folder: GameCopy) {
    void run(async () => {
      await gameStorage.delete(folder);
      dialog.close();
      if (expanded === folder.id) expanded = null;
    });
  }

  function deleteFile(file: ImportedFile) {
    void run(async () => {
      await gameStorage.deleteFile(file);
      dialog.close();
    });
  }

  function confirmDeleteShots(folder: ScreenshotFolder) {
    activeShots = folder;
    show("delete-shots", t("{0} 张", folder.count) + " · " + storageSize(folder.bytes));
  }

  function deleteShots(folder: ScreenshotFolder) {
    void run(async () => {
      await gameStorage.deleteScreenshots(folder.gameId);
      dialog.close();
    });
  }

  function revealShots(id: string) {
    if (preview) show("open", t("截图"));
    else void run(() => gameStorage.revealScreenshots(id));
  }

  function deleteOrphans() {
    void run(async () => {
      await gameStorage.deleteOrphans();
      dialog.close();
      expanded = null;
    });
  }

  async function clearOneCache(id: string) {
    if (clearingCache || !location || location.cacheBytes === 0) return;
    clearingCache = true;
    problem = "";
    try {
      await gameStorage.clearGameCache(id);
      if (location) location = { ...location, cacheBytes: 0 };
    } catch (error) {
      problem = String(error);
    } finally {
      clearingCache = false;
    }
  }

  function openGame(id: string) {
    nav.go({ name: "game-files", gameId: id });
  }
</script>

{#snippet actions(label: string, folder?: GameCopy | null, canReveal = true)}
  <div class="actions">
    {#if canReveal}<button class="primary" disabled={busy} onclick={() => reveal(label, folder ?? undefined)}>{t("打开所在文件夹")}</button>{/if}
    {#if folder}
      <button class={canReveal ? "secondary" : "primary"} disabled={busy} onclick={() => exportCopy(folder)}>{t("复制到其他位置…")}</button>
      <button class="quiet destructive" disabled={busy} onclick={() => show("delete", displayCopy(folder), folder)}>{t("删除本地副本")}</button>
    {/if}
    {#if game && !game.offline}
      {@const relocating = library.relocating === game.id}
      <button class="quiet" disabled={busy || relocating} onclick={() => void run(async () => { await library.relocate(game.id); })}>{t("重新定位…")}</button>
    {/if}
  </div>
{/snippet}

<Subpage title={t(gameId ? "游戏文件" : "游戏存储")} grouped={!!game}>
  {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
  {#if busy || loading}<p role="status" class="sub">{game && library.relocating === game.id && library.relocateStatus ? library.relocateStatus : t(busy ? "正在处理…" : "正在读取文件夹…")}</p>{/if}
  {#if game}
    <section class="sec file-location">
      <div class="game">
        <Cover {game} style="width: 65px; flex: none" />
        <div><h2>{game.title}</h2>{#if game.offline || location || blocked}<span class="sub">{t(locationLabel)}</span>{/if}</div>
      </div>
      <div class="mono path">{blocked ? game.path : (location?.displayPath ?? "")}</div>
      {#if blocked}
        {@const relocating = library.relocating === game.id}
        <div class="actions">
          <button class="primary" disabled={busy || androidStorage.busy} onclick={() => androidStorage.request()}>{t("去授权")}</button>
          <button class="quiet" disabled={busy || relocating} onclick={() => void run(async () => { await library.relocate(game.id); })}>{t("重新定位…")}</button>
        </div>
      {:else if game.offline}
        {@const relocating = library.relocating === game.id}
        <button class="primary" disabled={busy || relocating} onclick={() => void run(async () => { if (preview) game.path = "~/Games/" + game.title; await library.relocate(game.id); })}>{t("重新定位…")}</button>
      {:else if location}
        {#if gameFolder}<p class="sub">{storageSize(gameFolder.bytes)} · {t("关联 {0} 个游戏", gameStorage.linked(gameFolder).length)}</p>{/if}
        {@render actions(location.displayPath, gameFolder, location.canReveal)}
        {#if gameFolder}<NetworkGame id={gameFolder.id} gameId={game.id} onchange={() => void gameStorage.refresh()} />{/if}
      {/if}
    </section>
    {#if attachedFiles.length || location}
      <section class="sec file-details">
        {#if attachedFiles.length}
          <section class="group">
            <h3>{t("已导入的光盘与字体")}</h3>
            {#each attachedFiles as file (file.id)}
              <div class="file-row" transition:unfold>
                <div class="file-info">
                  <strong>{file.name}</strong>
                  <span class="sub">{fileKindLabel(file)}</span>
                </div>
                <span class="size">{storageSize(file.bytes)}</span>
                <button class="quiet destructive" disabled={busy} onclick={() => show("delete-file", displayFile(file), undefined, file)}>{t("移除")}</button>
              </div>
            {/each}
          </section>
        {/if}
        {#if location}
          <div class="cache-row">
            <span class="cache-title"><span class="symbol"><Icon name="disk" size={18} /></span>{t("图形缓存")}</span>
            <span class="size">{location.cacheBytes > 0 ? storageSize(location.cacheBytes) : t("无缓存")}</span>
            <button class="quiet" disabled={busy || clearingCache || location.cacheBytes === 0} onclick={() => void clearOneCache(game.id)}>
              {clearingCache ? t("正在清除…") : t("清除")}
            </button>
          </div>
          <!-- Screenshots taken in this game (HOST-SES-14). -->
          <div class="shot-row">
            <span class="cache-title"><span class="symbol"><Icon name="camera" size={18} /></span>{t("截图")}</span>
            <span class="size">{shots ? `${t("{0} 张", shots.count)} · ${storageSize(shots.bytes)}` : t("无截图")}</span>
            <button class="quiet" disabled={busy} onclick={() => revealShots(game.id)}>{t("打开截图文件夹")}</button>
            {#if shots}
              {@const folder = shots}
              <button class="quiet destructive" disabled={busy} onclick={() => confirmDeleteShots(folder)}>{t("删除")}</button>
            {/if}
          </div>
        {/if}
      </section>
    {/if}
  {:else if !gameId && !loading}
    <div class="summary"><strong>{storageSize(gameStorage.total)}</strong><span>{t("Hitode 游戏存储")}</span></div>
    <NetworkLimit onchange={() => void gameStorage.refresh()} />

    {#if gameStorage.orphanBytes > 0}
      <section class="orphans">
        <div class="orphans-head">
          <div>
            <strong>{t("未关联游戏")} · {storageSize(gameStorage.orphanBytes)}</strong>
            <p class="sub">{t("这些内部副本、导入文件或截图已不在游戏库中使用，可安全释放。")}</p>
          </div>
          <button class="primary destructive-button" disabled={busy} onclick={() => show("delete-orphans", storageSize(gameStorage.orphanBytes))}>{t("全部清理")}</button>
        </div>
        {#each gameStorage.orphanFolders as folder (folder.id)}
          <div class="file-row" transition:unfold>
            <div class="file-info">
              <strong>{folder.name}</strong>
              <span class="sub">{t("Hitode 内部副本")}</span>
            </div>
            <span class="size">{storageSize(folder.bytes)}</span>
            <button class="quiet destructive" disabled={busy} onclick={() => show("delete", displayCopy(folder), folder)}>{t("删除")}</button>
          </div>
        {/each}
        {#each gameStorage.orphanScreenshots as folder (folder.gameId)}
          <div class="file-row" transition:unfold>
            <div class="file-info">
              <strong>{t("截图")} · {t("{0} 张", folder.count)}</strong>
              <span class="sub">{t("已移出游戏库的游戏")}</span>
            </div>
            <span class="size">{storageSize(folder.bytes)}</span>
            <button class="quiet destructive" disabled={busy} onclick={() => confirmDeleteShots(folder)}>{t("删除")}</button>
          </div>
        {/each}
        {#each gameStorage.orphanFiles as file (file.id)}
          <div class="file-row" transition:unfold>
            <div class="file-info">
              <strong>{file.name}</strong>
              <span class="sub">{fileKindLabel(file)}</span>
            </div>
            <span class="size">{storageSize(file.bytes)}</span>
            <button class="quiet destructive" disabled={busy} onclick={() => show("delete-file", displayFile(file), undefined, file)}>{t("删除")}</button>
          </div>
        {/each}
      </section>
    {/if}

    <div class="folders">
      {#each linkedFolders as folder (folder.id)}
        {@const linked = gameStorage.linked(folder)}
        {@const stack = linked.slice(0, 3)}
        {@const open = expanded === folder.id}
        <section class="folder" transition:unfold>
          <button class="folder-row" aria-expanded={open} onclick={() => expanded = open ? null : folder.id}>
            <span class="stack" aria-hidden="true">
              {#if !stack.length}<Icon name="folder" size={24} />{/if}
              {#each stack as item, i (item.id)}
                {@const offset = i - (stack.length - 1) / 2}
                <span class="fan-card" style:transform={`translateX(${offset * 16}px) rotate(${offset * 26}deg)`} style:z-index={stack.length - i}><Cover game={item} /></span>
              {/each}
            </span>
            <span class="folder-name"><strong>{folderLabel(folder, linked)}</strong><span class="sub">{t("关联 {0} 个游戏", linked.length)}</span></span>
            <span class="size">{storageSize(folder.bytes)}</span>
            <Icon name={open ? "chevron-down" : "chevron-right"} size={15} />
          </button>
          {#if open}
            <div class="expanded" transition:expand>
              <div class="mono path">{displayCopy(folder)}</div>
              {#if linked.length}
                <div class="sub">{t("关联游戏")}</div>
                <div class="linked">
                  {#each linked as item (item.id)}
                    <button class="quiet linked-game" onclick={() => openGame(item.id)}>
                      <Cover game={item} style="width: 52px" /><span>{item.title}</span>
                    </button>
                  {/each}
                </div>
              {/if}
              {@render actions(displayCopy(folder), folder, preview || device.platform !== "ios")}
            </div>
          {/if}
        </section>
      {/each}
      {#if linkedFiles.length}
        <section class="group">
          <h3>{t("已导入的光盘与字体")}</h3>
          {#each linkedFiles as file (file.id)}
            {@const linked = gameStorage.linkedFile(file)}
            <div class="file-row" transition:unfold>
              <div class="file-info">
                <strong>{file.name}</strong>
                <span class="sub">{fileKindLabel(file)} · {linked.map((item) => item.title).join("、")}</span>
              </div>
              <span class="size">{storageSize(file.bytes)}</span>
              <button class="quiet destructive" disabled={busy} onclick={() => show("delete-file", displayFile(file), undefined, file)}>{t("移除")}</button>
            </div>
          {/each}
        </section>
      {/if}
      {#if !gameStorage.folders.length && !gameStorage.files.length}<p class="sub">{t("没有内部副本")}</p>{/if}
    </div>
  {/if}
</Subpage>

<dialog class="soft" bind:this={dialog} onclose={() => { dialogOpen = false; }} aria-labelledby="storage-dialog-title" oncancel={(e) => { if (busy) e.preventDefault(); }}>
  <h2 id="storage-dialog-title">{t(
    operation === "delete" ? "删除本地副本"
    : operation === "delete-file" ? "删除导入的文件"
    : operation === "delete-orphans" ? "清理未关联文件"
    : operation === "delete-shots" ? "删除截图"
    : operation === "copy" ? "复制到其他位置…"
    : operation === "copied" ? "复制完成"
    : "打开所在文件夹"
  )}</h2>
  {#if operation !== "delete-orphans"}<div class="mono path">{path}</div>{/if}
  {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
  {#if busy}<p role="status" class="sub">{t("正在处理…")}</p>{/if}
  {#if operation === "delete" && active}
    {@const folder = active}
    {@const linked = gameStorage.linked(folder)}
    <p>{t("此文件夹里的存档和补丁也会一起删除。")}</p>
    {#if linked.some((item) => network.savesOf(item.id)?.trouble)}<p class="destructive">{t("有存档尚未同步到服务器。")}</p>{/if}
    {#if linked.length}<p>{t("这些游戏会保留在库中：{0}", linked.map((item) => item.title).join("、"))}</p>{/if}
    <div class="actions"><button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("取消")}</button><button class="primary destructive-button" disabled={busy} onclick={() => deleteCopy(folder)}>{t("删除本地副本")}</button></div>
  {:else if operation === "delete-file" && activeFile}
    {@const file = activeFile}
    <p>{t("将删除此导入副本（{0}）。", storageSize(file.bytes))}</p>
    <div class="actions"><button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("取消")}</button><button class="primary destructive-button" disabled={busy} onclick={() => deleteFile(file)}>{t("删除")}</button></div>
  {:else if operation === "delete-shots" && activeShots}
    {@const folder = activeShots}
    <p>{t("将删除这 {0} 张截图（{1}）。", folder.count, storageSize(folder.bytes))}</p>
    <div class="actions"><button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("取消")}</button><button class="primary destructive-button" disabled={busy} onclick={() => deleteShots(folder)}>{t("删除")}</button></div>
  {:else if operation === "delete-orphans"}
    <p>{t("将删除所有未关联游戏的内部副本、导入文件与截图，共释放 {0}。", path)}</p>
    <div class="actions"><button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("取消")}</button><button class="primary destructive-button" disabled={busy} onclick={() => deleteOrphans()}>{t("全部清理")}</button></div>
  {:else if operation === "copy"}
    <div class="actions"><button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("取消")}</button><button class="primary" onclick={() => operation = "copied"}>{t("复制到这里")}</button></div>
  {:else if operation === "copied" && active}
    {@const folder = active}
    <div class="actions">
      <button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("完成")}</button>
      {#if exportedPath && gameStorage.linked(folder).length}
        {@const destination = exportedPath}
        <button class="primary" disabled={busy} onclick={() => void run(async () => { await gameStorage.moveLinks(folder, destination); dialog.close(); })}>{t("改用新位置")}</button>
      {/if}
    </div>
  {:else}
    <div class="folder-contents mono">Game.exe<br />Data/<br />Save/</div>
    <button class="secondary" disabled={busy} onclick={() => dialog.close()}>{t("关闭")}</button>
  {/if}
</dialog>

<style>
  .file-location, .file-details { min-width: 0; }
  :global([data-panels="cards"]) .file-details:not(:has(.group)) {
    display: flex;
    flex-direction: column;
    align-self: stretch;
  }
  :global([data-panels="cards"]) .file-details :is(.cache-row, .shot-row) { flex: 1 0 auto; }
  .symbol { display: none; }
  :global([data-panels="cards"]) .file-details .cache-title {
    display: flex;
    align-items: center;
    gap: 12px;
    white-space: nowrap;
  }
  :global([data-panels="cards"]) .file-details .cache-row { flex-wrap: wrap; }
  :global([data-panels="cards"]) .file-details .symbol {
    display: grid;
    place-items: center;
    width: 38px;
    height: 38px;
    border-radius: 50%;
    background: var(--control-fill);
    color: var(--accent);
  }
  :global([data-panels="cards"]) .file-details :is(.shot-row, .cache-row) > .quiet:not(.destructive) {
    border-radius: 99px;
    background: var(--field);
    padding-inline: 14px;
  }
  :global([data-panels="cards"]) .file-details :is(.shot-row, .cache-row) > .quiet:hover:not(:disabled, .destructive) {
    background: var(--control-fill);
    color: var(--accent);
  }
  :global([data-panels="cards"]) .game { gap: 16px; flex-wrap: nowrap; }
  :global([data-panels="cards"]) .game :global(.cv) { border-radius: 12px; box-shadow: var(--shadow); }
  :global([data-panels="cards"]) .file-location .game h2 { color: var(--fg); font-size: 19px; margin-bottom: 4px; }
  :global([data-panels="cards"]) .file-location .path {
    padding: 12px 14px;
    border-radius: 14px;
    background: var(--field);
    margin-bottom: 18px;
    overflow-wrap: anywhere;
  }
  :global([data-panels="cards"]) .file-details > :first-child { margin-top: 0; padding-top: 0; border: 0; }
  :global([data-panels="cards"]) .file-details .group h3 { margin-top: 0; color: var(--accent); }
  :global([data-panels="cards"]) .file-details .shot-row { border-top: 1px solid var(--line); padding-top: 12px; }
  h2 { margin: 0; font-size: 17px; }
  h3 { margin: 22px 0 8px; font-size: 12px; font-weight: 500; color: var(--fg3); letter-spacing: 0.04em; }
  .game, .summary, .actions { display: flex; align-items: center; flex-wrap: wrap; gap: 10px; }
  .game { margin-bottom: 14px; }
  .game > div { min-width: 0; overflow-wrap: anywhere; }
  .sub, .summary span { color: var(--fg3); font-size: 13px; }
  .summary { align-items: baseline; margin-bottom: 18px; }
  .summary strong { font-size: 24px; font-variant-numeric: tabular-nums; }
  .orphans { margin-bottom: 20px; padding: 14px 16px; border-radius: 12px; background: var(--field); }
  .orphans-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; margin-bottom: 8px; }
  .orphans-head p { margin: 4px 0 0; }
  .group { margin-top: 12px; }
  .file-row { display: flex; align-items: center; gap: 12px; padding: 10px 0; border-top: 1px solid var(--line); }
  .file-row button { flex: 0 0 auto; white-space: nowrap; }
  .file-info { flex: 1; min-width: 0; display: grid; gap: 2px; overflow-wrap: anywhere; }
  .cache-row { margin-top: 24px; padding-top: 14px; border-top: 1px solid var(--line); display: flex; align-items: center; gap: 12px; }
  .cache-title { flex: 1; font-size: 14px; }
  .shot-row { margin-top: 12px; display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
  .cache-row button[disabled] { cursor: default; color: var(--fg3); background: transparent; }
  .folder { border-top: 1px solid var(--line); }
  .folder-row { width: 100%; border: 0; background: transparent; color: var(--fg); display: grid; grid-template-columns: 60px minmax(0,1fr) auto 15px; align-items: center; gap: 10px; padding: 8px 4px; text-align: start; cursor: pointer; }
  .folder-row:hover { background: var(--hover); }
  .folder-row:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  .folder-name { display: grid; overflow-wrap: anywhere; }
  .size { white-space: nowrap; font-variant-numeric: tabular-nums; color: var(--fg3); font-size: 13px; }
  .stack { display: grid; place-items: center; position: relative; height: 52px; color: var(--fg3); }
  .fan-card { width: 30px; position: absolute; }
  .expanded { padding: 6px 4px 16px; }
  .path { margin: 8px 0 12px; }
  .linked { display: flex; gap: 4px; flex-wrap: wrap; margin: 2px 0 12px; }
  .linked-game { width: 78px; display: grid; justify-items: start; gap: 5px; overflow-wrap: anywhere; text-align: start; }
  .destructive { color: var(--danger); }
  .destructive-button { background: var(--danger); }
  :global(:root[data-theme="dark"]) .destructive-button { color: var(--bg); }
  dialog { box-sizing: border-box; color: var(--fg); background: var(--pop); border: 1px solid var(--line); border-radius: 16px; box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08); padding: 22px 24px 20px; width: min(440px, calc(100% - 32px)); }
  dialog::backdrop { background: rgba(0, 0, 0, 0.42); }
  dialog .actions { justify-content: flex-end; margin-top: 16px; }
  .folder-contents { margin: 8px 0 16px; line-height: 1.9; }
</style>
