<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import Icon from "./Icon.svelte";
  import { onMount, tick, untrack } from "svelte";
  import { RequestSequence } from "../lib/save-sync-health";
  import { call } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import type { LibraryGame } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { type PassphraseSource, formatPlatform, pickRepositoryFolder, setGameWorkKey } from "../lib/save-sync.svelte";
  import { formatSaveTime, type BatchExportOutcome, type ExportOutcome } from "../lib/saves.svelte";
  import { storageSize } from "../lib/storage";
  import CloudPanel from "./CloudPanel.svelte";

  type Entry = {
    workTitle: string | null; codepage: number | null;
    workKey: string; syncSetId: string; setName: string; revId: string; contentDigest: string;
    deviceId: string; deviceName: string; platform: string; updatedAt: number;
    fileCount: number; totalBytes: number; exeName: string | null; locations: string[];
    matchedGameId: string | null; matchedGameTitle: string | null;
  };
  type View = { repoId: string; encrypted: boolean; entries: Entry[]; failed: string[] };
  type Target = { id: string | null; title: string; needsPassphrase: boolean };
  let { initial, sources, targets, busy = $bindable(), onclose }: {
    initial: Target | null;
    targets: Target[];
    sources: PassphraseSource[];
    busy: boolean;
    onclose: () => void;
  } = $props();

  let target = $state.raw(untrack(() => initial));
  const requests = new RequestSequence();
  let loading = $state<HTMLElement>();
  let reading = $state(false);
  let picker = $state<HTMLButtonElement>();
  let path = $state("");
  let passphrase = $state("");
  let show = $state(false);
  let slot = $state(untrack(() => sources[0]?.slot ?? ""));
  let savedPassphraseSlot = $state<string | null>(null);
  let view = $state.raw<View | null>(null);
  let query = $state("");
  let unmatchedOnly = $state(false);
  let binding = $state.raw<Entry | null>(null);
  let gameId = $state("");
  let error = $state("");
  let notice = $state("");
  let progress = $state("");
  let search = $state<HTMLInputElement>();
  let password = $state<HTMLInputElement>();
  const unmatchedCount = $derived((view?.entries ?? []).filter((e) => !e.matchedGameId).length);
  const showUnmatchedFilter = $derived(unmatchedCount > 0 && unmatchedCount < (view?.entries.length ?? 0));
  const sortedGames = $derived([...library.games].sort((a, b) => a.title.localeCompare(b.title)));
  const entries = $derived.by(() => {
    const needle = query.trim().toLowerCase();
    return (view?.entries ?? []).filter(e =>
      (!unmatchedOnly || !e.matchedGameId) &&
      (!needle ||
        [e.matchedGameTitle, e.workTitle, e.workKey, e.setName, e.exeName, e.deviceName, ...e.locations]
          .some(s => s?.toLowerCase().includes(needle))),
    );
  });

  function source() {
    return target
      ? { kind: "configured", id: target.id, passphrase: passphrase || null }
      : { kind: "directory", path, savedPassphraseSlot, passphrase: savedPassphraseSlot ? null : passphrase || null };
  }

  async function run(label: string, action: (current: () => boolean) => Promise<void>, browsing = false) {
    if (busy) return;
    const current = requests.begin();
    reading = browsing;
    busy = true;
    progress = label;
    error = notice = "";
    try {
      if (browsing) {
        await tick();
        if (!current()) return;
        loading?.focus({ preventScroll: true });
      }
      await action(current);
    } catch (e) {
      if (!current()) return;
      if (/passphrase/i.test(String(e))) {
        view = null;
        passphrase = "";
        error = t("加密口令不正确，请重新输入。");
      } else error = String(e);
    } finally {
      if (current()) {
        busy = reading = false;
        progress = "";
        await tick();
        if (current() && !view) (target || path ? password : picker)?.focus();
        else if (current() && browsing) search?.focus();
      }
    }
  }

  async function load(current: () => boolean) {
    const result = await call<View>("save_sync_cloud_browse", { source: source() },
      { repoId: "", encrypted: false, entries: [], failed: [] });
    if (!current()) return;
    view = result;
    if (!view.encrypted) passphrase = "";
    binding = null;
  }

  async function open(saved: string | null = null) {
    savedPassphraseSlot = saved;
    show = false;
    if (saved) passphrase = "";
    await run(t("正在读取存档列表…"), load, true);
  }

  function reset() {
    requests.invalidate();
    show = false;
    savedPassphraseSlot = null;
    busy = reading = false;
    view = binding = null;
    unmatchedOnly = false;
    progress = error = notice = passphrase = query = gameId = "";
  }

  async function switchTarget(next: Target) {
    reset();
    target = next;
    if (!next.needsPassphrase) await open();
    else {
      await tick();
      password?.focus();
    }
  }

  onMount(() => {
    if (target && !target.needsPassphrase) void open();
    return () => { requests.invalidate(); passphrase = ""; };
  });

  async function pick() {
    await run(t("正在选择文件夹…"), async () => {
      const folder = await pickRepositoryFolder();
      if (folder) {
        path = folder;
        show = false;
        passphrase = "";
      }
    });
  }

  function exportSave(entry: Entry, rawZip: boolean) {
    return run(t("正在导出存档…"), async () => {
      const { workKey, syncSetId, revId, contentDigest } = entry;
      const result = await call<ExportOutcome | null>("save_sync_cloud_export_interactive", {
        source: source(), workKey, syncSetId, revId, contentDigest, rawZip,
        suggestedName: [entry.matchedGameTitle || workKey, entry.setName].join("_"),
      }, null);
      if (result) notice = t("已导出 {0}", displayWinPath(result.label));
    });
  }

  function exportAll() {
    return run(t("正在导出存档…"), async () => {
      const result = await call<BatchExportOutcome | null>("save_sync_cloud_export_all_interactive",
        { source: source(), rawZip: true }, null);
      if (result) {
        notice = t("已导出 {0} 个存档集到 {1}", result.count, displayWinPath(result.label));
        error = result.failed.join("\n");
      }
    });
  }

  function addGame(entry: Entry) {
    return run(t("加入游戏库"), async current => {
      const { workKey, workTitle, codepage } = entry;
      const exe = entry.exeName ?? "";
      const title = workTitle || exe.replace(/\.exe$/i, "").trim() || workKey;
      const game = await call<LibraryGame | null>("library_add_unlinked_work", { workKey, title, exe, codepage }, null);
      if (!game) return;
      library.put(game);
      if (!current() || !view) return;
      view = { ...view, entries: view.entries.map(row => row.workKey === workKey
        ? { ...row, matchedGameId: game.id, matchedGameTitle: game.title } : row) };
      binding = null;
      notice = t("已将「{0}」加入游戏库", game.title);
    });
  }

  function linkFolder(id: string) {
    return run(t("正在选择文件夹…"), async current => {
      const linked = await library.relocate(id);
      if (!current()) return;
      if (linked) notice = t("已关联 {0} 个游戏", 1);
      else if (library.relocateError?.id === id) error = library.relocateError.message;
    });
  }

  function bindGame(entry: Entry) {
    return run(t("正在读取存档列表…"), async current => {
      await setGameWorkKey(gameId, entry.workKey);
      await load(current);
      await tick();
      search?.focus();
    });
  }
</script>

<CloudPanel title={target ? (targets.length > 1 ? t("浏览存档…") : target.title) : t("从本地备份目录恢复…")} focus={target ? "input" : "button"}
  busy={busy && !reading} error="" notice="" done={false} onclose={() => { reset(); onclose(); }}>
  {#if target && targets.length > 1}
    <select class="field repository" aria-label={t("同步位置")} disabled={busy && !reading}
      onchange={e => switchTarget(targets[e.currentTarget.selectedIndex]!)}>
      {#each targets as option (option.id)}
        <option selected={target.id === option.id}>{option.title}</option>
      {/each}
    </select>
  {/if}
  {#if !view && !progress}
    <p>{target ? t("仅本次读取使用") : t("选择含 repo.json 的目录")}</p>
    {#if !target}
      <div class="toolbar">
        <button class="quiet" bind:this={picker} disabled={busy} onclick={pick}>{t("选择文件夹…")}</button>
        <bdi>{displayWinPath(path)}</bdi>
      </div>
    {/if}
    {#if !target && sources.length}
      <div class="toolbar">
        {#if sources.length > 1}
          <select class="field" aria-label={t("使用本机已保存口令")} disabled={busy} bind:value={slot}>
            {#each sources as source (source.slot)}
              <option value={source.slot}>{source.label}</option>
            {/each}
          </select>
        {/if}
        <button class="quiet" disabled={busy || !path}
          onclick={() => open(sources.find(s => s.slot === slot)?.slot ?? sources[0]!.slot)}>{t("使用本机已保存口令")}</button>
      </div>
    {/if}
    <form class="toolbar" onsubmit={(event) => { event.preventDefault(); void open(); }}>
      <input class="field" type={show ? "text" : "password"} autocomplete="off" spellcheck="false" aria-label={t("加密口令")}
        placeholder={target ? t("加密口令") : t("加密口令（未加密请留空）")} bind:this={password} bind:value={passphrase} disabled={busy} />
      <button type="button" class="quiet" disabled={busy} onclick={() => show = !show}>{show ? t("隐藏") : t("显示")}</button>
      {#if passphrase}
        <button type="button" class="quiet" disabled={busy} onclick={() => run("", async () => {
          await navigator.clipboard.writeText(passphrase);
          notice = t("已复制加密口令");
        })}>{t("复制")}</button>
      {/if}
      <button class="primary" disabled={busy || (!target && !path)}>{t("读取存档列表")}</button>
    </form>
  {/if}
  {#if progress || notice}<p role="status" tabindex="-1" bind:this={loading}>{progress || notice}</p>{/if}
  {#if error}<p role="alert">{error}</p>{/if}
  {#if view}
    <div class="toolbar">
      <input class="field" type="search" placeholder={t("搜索游戏、设备或路径")} aria-label={t("搜索游戏、设备或路径")}
        bind:this={search} bind:value={query} />
      <button class="primary" disabled={busy || !view.entries.length} onclick={exportAll}>{t("全部导出为 ZIP…")}</button>
    </div>
    {#if view.entries.length > 0}
      <div class="browse-meta">
        <span class="count tabular">{entries.length} / {view.entries.length}</span>
        {#if showUnmatchedFilter}
          <div class="row-acts">
            <button class="quiet" aria-pressed={!unmatchedOnly} class:active-filter={!unmatchedOnly} type="button" onclick={() => (unmatchedOnly = false)}>
              {t("全部")}
            </button>
            <button class="quiet" aria-pressed={unmatchedOnly} class:active-filter={unmatchedOnly} type="button" onclick={() => (unmatchedOnly = true)}>
              {t("未关联")} ({unmatchedCount})
            </button>
          </div>
        {/if}
      </div>
    {/if}
    {#if view.failed.length}
      <details class="warning">
        <summary class="sync-disclosure" tabindex="0">{t("有 {0} 项无法读取", view.failed.length)} <Icon name="chevron-down" size={14} /></summary>
        {#each view.failed as failure}<p>{failure}</p>{/each}
      </details>
    {/if}
    <div class="list" aria-busy={busy}>
      {#each entries as entry (entry)}
        {@const title = entry.matchedGameTitle || entry.workTitle}
        <article>
          <strong>{title || entry.setName} · {title ? entry.setName : entry.workKey}</strong>
          <p>{entry.deviceName || entry.deviceId} · {formatSaveTime(entry.updatedAt)} · {t("{0} 个文件", entry.fileCount)} · {storageSize(entry.totalBytes)}</p>
          {#if title || entry.exeName || entry.locations.length}
            <details>
              <summary class="sync-disclosure" tabindex="0">{t("存档位置")} <Icon name="chevron-down" size={14} /></summary>
              <p>{formatPlatform(entry.platform)}{#if entry.exeName} · <bdi>{entry.exeName}</bdi>{/if}</p>
              {#if title}<bdi>{entry.workKey}</bdi>{/if}
              {#each entry.locations as location}<div><bdi>{location}</bdi></div>{/each}
            </details>
          {/if}
          <div class="row-acts">
            <button class="secondary" disabled={busy} onclick={() => exportSave(entry, true)}>{t("导出 ZIP")}</button>
            <button class="quiet" disabled={busy} onclick={() => exportSave(entry, false)}>{t("导出 .htsave")}</button>
            {#if entry.matchedGameId}
              <button class="quiet" disabled={busy}
                onclick={() => nav.go({ name: "game-saves", gameId: entry.matchedGameId! }, { focusSync: true })}>{t("管理存档")}</button>
              {#if device.windowsNative && library.get(entry.matchedGameId)?.offline === "unlinked"}
                <button class="quiet" disabled={busy} onclick={() => linkFolder(entry.matchedGameId!)}>{t("关联本机文件夹…")}</button>
              {/if}
            {:else}
              {#if device.windowsNative}
                <button class="quiet" disabled={busy} onclick={() => addGame(entry)}>{t("加入游戏库")}</button>
              {/if}
              {#if library.games.length}
                <button class="quiet" disabled={busy} aria-expanded={binding === entry}
                  onclick={() => { binding = binding === entry ? null : entry; gameId = ""; }}>{t("绑定到本机游戏…")}</button>
              {/if}
            {/if}
          </div>
          {#if binding === entry}
            <p>{t("会更改此游戏的同步标识")}</p>
            <div class="toolbar">
              <select class="field" aria-label={t("绑定到本机游戏…")} bind:value={gameId} disabled={busy}>
                <option value="" disabled>{t("选择本机游戏")}</option>
                {#each sortedGames as game (game.id)}
                  <option value={game.id}>{game.title}</option>
                {/each}
              </select>
              <button class="primary" disabled={busy || !gameId} onclick={() => bindGame(entry)}>{t("确认绑定")}</button>
            </div>
          {/if}
        </article>
      {:else}
        <p>{t("没有符合条件的存档")}</p>
      {/each}
    </div>
  {/if}
  {#snippet actions()}
    {#if view}
      <button class="quiet" disabled={busy} onclick={() => open(savedPassphraseSlot)}>{t("刷新")}</button>
    {/if}
  {/snippet}
</CloudPanel>

<style>
  .field.repository { flex: none; width: 100%; min-height: var(--control-height); }
  .toolbar { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .row-acts { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; margin-top: 2px; }
  .browse-meta { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; }
  .count { font-size: var(--text-caption); color: var(--fg3); font-variant-numeric: tabular-nums; }
  .active-filter { --act-fill: 20%; font-weight: 600; }
  .field { flex: 1 1 13rem; min-width: 0; max-width: 100%; }
  button { white-space: normal; max-width: 100%; }
  .list { max-height: 52vh; overflow: auto; overscroll-behavior: contain; padding-inline-end: 4px; }
  article { display: grid; grid-template-columns: minmax(0, 1fr); overflow-wrap: anywhere; gap: 6px; padding: 12px 0; border-top: 1px solid var(--line); }
  article:first-child { border-top: none; }
  p, details, bdi { margin: 0; color: var(--fg3); font-size: var(--text-caption); line-height: 1.45; }
  details[open] { padding-bottom: var(--inline-gap); }
  .warning p { color: var(--danger); }
  [role="status"] { color: var(--fg2); font-size: var(--text-body); }
  .warning, [role="alert"] { color: var(--danger); white-space: pre-wrap; max-height: 9rem; overflow: auto; }
</style>
