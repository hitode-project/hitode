<script lang="ts">
  import { onMount } from "svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import { library } from "../lib/library.svelte";
  import { gameStorage } from "../lib/game-storage.svelte";
  import { storageSize } from "../lib/storage";
  import { t } from "../lib/i18n.svelte";
  import { batchTargets, coverQuery } from "../lib/cover-crop";
  import { effectiveCoverFilter } from "../lib/cover-upscale-policy";
  import { refreshCover, searchNovels, type Candidates } from "../lib/cover-art";
  import { workKey } from "../lib/metadata";
  import { fillFromNextmoe, explainMetadata, lacksNextmoe } from "../lib/metadata-link.svelte";
  import type { Game } from "../lib/types";
  import Cover from "./Cover.svelte";
  import CoverEditor from "./CoverEditor.svelte";
  import UpscalingSelect from "./UpscalingSelect.svelte";
  import Vndb from "./Vndb.svelte";
  import Icon from "./Icon.svelte";
  import { segGlide } from "../lib/seg-glide";

  const qualities = [["high", "高"], ["medium", "中"], ["low", "低"]] as const;
  const thresholds = [["720p", "720p"], ["1080p", "1080p"], ["1440p", "1440p"], ["all", "全部"]] as const;
  const thresholdDisabled = $derived(effectiveCoverFilter(prefs.coverFilter, prefs.filter) === "off");
  let query = $state(""),
    replace = $state(false),
    includeNames = $state(false),
    missing = $state(false);
  let running = $state(false),
    stopping = $state(false),
    cleaning = $state(false);
  let editingId = $state<string | null>(null),
    linkingId = $state<string | null>(null);
  const editing = $derived(editingId ? library.get(editingId) : undefined);
  const linking = $derived(linkingId ? library.get(linkingId) : undefined);
  const unused = $derived(gameStorage.orphanCoverBytes);
  let error = $state(""),
    current = $state(""),
    total = $state(0);
  let outcomes = $state<
    Record<string, { state: "done" | "review" | "failed"; candidates?: Candidates; error?: string }>
  >({});
  const filtered = $derived(
    library.games.filter(
      (g) =>
        (!missing || !g.coverUrl) &&
        [g.title, workKey(g)?.id, g.vndb?.title, g.vndb?.alttitle, ...(g.works ?? []).map((work) => work.title)].some((s) =>
          s?.toLowerCase().includes(query.trim().toLowerCase()),
        ),
    ),
  );
  const targets = $derived(
    batchTargets(
      filtered.filter((g) => g.vndb || (includeNames && !workKey(g))),
      replace,
    ),
  );
  const states = $derived(Object.values(outcomes));
  const done = $derived(states.filter((o) => o.state === "done").length);
  const failed = $derived(states.filter((o) => o.state === "failed").length);
  const bytes = $derived(gameStorage.summary?.coverBytes ?? 0);
  let disposed = false;
  let fillController: AbortController | null = null;
  function stop() {
    stopping = true;
    fillController?.abort();
  }
  onMount(() => {
    void storage();
    return () => {
      disposed = true;
      fillController?.abort();
    };
  });
  async function storage(remove = false) {
    cleaning = true;
    error = "";
    try {
      if (remove) await gameStorage.cleanUnusedCovers();
      else await Promise.all([gameStorage.measureUnusedCovers(), gameStorage.refreshSummary()]);
    } catch (e) {
      error = explainMetadata(e);
    } finally {
      cleaning = false;
    }
  }
  const unfilled = $derived(library.games.filter(lacksNextmoe).length);
  let filled = $state<number | null>(null);
  async function fill() {
    if (running) return;
    running = true;
    stopping = false;
    total = 0;
    filled = null;
    error = "";
    fillController = new AbortController();
    try {
      filled = await fillFromNextmoe(fillController.signal);
    } catch (e) {
      error = explainMetadata(e);
    } finally {
      fillController = null;
      running = false;
    }
  }
  async function batch() {
    if (running) return;
    const queue = [...targets];
    filled = null;
    outcomes = {};
    error = "";
    total = queue.length;
    stopping = false;
    running = true;
    for (const game of queue) {
      if (stopping || disposed) break;
      current = game.vndb?.title || game.title;
      try {
        if (game.vndb) {
          await refreshCover(game, replace);
          outcomes[game.id] = { state: "done" };
        } else {
          const candidates = await searchNovels(coverQuery(game));
          outcomes[game.id] = { state: "review", candidates };
        }
      } catch (e) {
        outcomes[game.id] = { state: "failed", error: explainMetadata(e) };
        if (String(e).includes("rate limit")) {
          stopping = true;
          error = explainMetadata(e);
          break;
        }
      }
    }
    current = "";
    running = false;
    if (!disposed && !error) await storage();
  }
  function finish(game: Game) {
    if (outcomes[game.id]) outcomes[game.id] = { state: "done" };
    void storage();
  }
</script>

<div class="manager">
  <div class="summary">
    <div>
      <strong>{t("封面")} · {storageSize(bytes)}</strong>
      <small>{t("仅清理未被游戏或归档引用的图片")}</small>
    </div>
    <button class="quiet" disabled={running || cleaning || !unused} onclick={() => storage(true)}
      >{t("清理")} {storageSize(unused)}</button
    >
  </div>
  <div class="quality">
    <strong>{t("封面质量")}</strong>
    <div class="seg" role="group" aria-label={t("封面质量")} {@attach segGlide}>
      {#each qualities as [value, label]}
        <button class:on={prefs.coverQuality === value} aria-pressed={prefs.coverQuality === value} disabled={running}
          onclick={() => setPref("coverQuality", value)}>{t(label)}</button>
      {/each}
    </div>
  </div>
  <div class="quality">
    <strong>{t("封面超分辨率")}</strong>
    <UpscalingSelect
      value={prefs.coverFilter}
      inherit={prefs.filter}
      coverModels
      onpick={(value) => setPref("coverFilter", value)}
    />
  </div>
  <div class="quality" class:disabled={thresholdDisabled}>
    <strong>{t("自动超分阈值")}</strong>
    <div class="seg" role="group" aria-label={t("自动超分阈值")} {@attach segGlide}>
      {#each thresholds as [value, label]}
        <button class:on={prefs.coverUpscaleThreshold === value} aria-pressed={prefs.coverUpscaleThreshold === value}
          disabled={thresholdDisabled} onclick={() => setPref("coverUpscaleThreshold", value)}>{value === "all" ? t(label) : label}</button>
      {/each}
    </div>
  </div>
  <div class="bar">
    <label class="field"
      ><Icon name="search" size={16} /><input
        type="search"
        placeholder={t("名称或 ID")}
        bind:value={query}
        disabled={running}
      /></label
    >
    {#if running}<button class="primary" disabled={stopping} onclick={stop}
        >{stopping ? t("正在停止…") : t("停止")}</button
      >
    {:else}<button class="primary" disabled={!targets.length || cleaning} onclick={batch}
        >{t("重新刮削")} · {targets.length}</button
      >{/if}
  </div>
  <div class="filters">
    <label><input type="checkbox" disabled={running} bind:checked={missing} />{t("仅缺失封面")}</label>
    <label><input type="checkbox" disabled={running} bind:checked={replace} />{t("替换自定义封面")}</label>
    <label><input type="checkbox" disabled={running} bind:checked={includeNames} />{t("搜索未关联游戏")}</label>
  </div>
  {#if includeNames}<small>{t("确认作品后才会关联")}</small>{/if}
  {#if unfilled || filled !== null}
    <div class="fill">
      <button class="quiet" disabled={running || !unfilled} onclick={fill}>{t("从 NextMoe 获取简介与横图 · {0}", unfilled)}</button>
      <small role="status">{filled === null ? "" : (stopping ? t("已停止") + " · " : "") + t("已补充 {0} 部作品的资料", filled)}</small>
    </div>
  {/if}
  {#if total}
    <div role="status" class="status">
      {#if running}<progress value={states.length} max={total}></progress>{current} · {states.length} / {total}
      {:else}{stopping ? t("已停止") + " · " : ""}{t(
          "已更新 {0}，待确认 {1}，失败 {2}",
          done,
          states.length - done - failed,
          failed,
        )}{/if}
    </div>
  {/if}
  {#if error}<small role="alert">{error}</small>{/if}
  <div class="list">
    {#each filtered as game (game.id)}
      {@const result = outcomes[game.id]}
      <div class="item">
        <button
          class="edit"
          disabled={running}
          onclick={() => (editingId = game.id)}
          aria-label={t("更换封面") + " · " + game.title}
        >
          <span class="art"><Cover {game} lazy windowed /></span>
          <span class="meta"
            ><strong>{game.vndb?.title || game.title}</strong>
            <small
              >{workKey(game)?.id ?? t("未关联")}{game.vndb && game.vndb.title !== game.title
                ? " · " + game.title
                : ""}{game.customCover ? " · " + t("自定义") : ""}{game.immersiveCover || game.works?.some((w) => w.banner)
                ? " · " + t("沉浸主图")
                : ""}</small
            >
            {#if result?.state === "failed"}<small role="alert">{result.error}</small>
            {:else if result?.state === "done"}<small class="ok">{t("已更新")}</small>{/if}
          </span></button
        >
        {#if !workKey(game)}<button class="quiet" disabled={running} onclick={() => (linkingId = game.id)}
            >{result?.candidates ? t("确认作品") : t("关联")}</button
          >{/if}
        <button class="quiet" disabled={running} onclick={() => (editingId = game.id)}>{t("选图")}</button>
      </div>
    {:else}<p>{t("没有找到作品")}</p>{/each}
  </div>
</div>
{#if editing}<CoverEditor
    game={editing}
    onclose={() => {
      editingId = null;
      void storage();
    }}
  />{/if}
{#if linking}
  {@const game = linking}
  <Vndb
    {game}
    initial={outcomes[game.id]?.candidates}
    onapplied={() => finish(game)}
    onclose={() => (linkingId = null)}
  />
{/if}

<style>
  .manager {
    container-type: inline-size;
    font-size: 14px;
    max-width: 980px;
    margin: auto;
  }
  .summary,
  .bar,
  .filters,
  .item,
  .edit,
  .filters label {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .summary {
    padding-bottom: 16px;
    border-bottom: 1px solid var(--line);
    justify-content: space-between;
    flex-wrap: wrap;
  }
  .quality {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    margin-top: 16px;
  }
  .quality.disabled {
    color: var(--fg3);
    --accent: var(--fg2);
    --accent-fill: var(--fg3);
    --seg-track: var(--line);
    --seg-thumb: var(--panel);
  }
  .quality > div {
    display: flex;
    flex-wrap: wrap;
    box-sizing: border-box;
    max-width: 100%;
    padding: 3px;
    border-radius: 22px;
    background: var(--field);
  }
  .quality button {
    all: unset;
    flex: 1;
    text-align: center;
    cursor: pointer;
    font-size: 13px;
    min-width: 44px;
    padding: 0 7px;
    height: 38px;
    border-radius: 20px;
    color: var(--fg2);
    transition: background-color var(--motion-base) ease, color var(--motion-fast) ease;
  }
  .quality button[aria-pressed="true"] {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  /* controls.css slides a thumb under the choice instead. */
  :global([data-panels="cards"]) .seg { isolation: isolate; gap: 2px; }
  :global([data-panels="cards"]) .seg button { position: relative; box-sizing: border-box; flex: none; padding: 0 12px; height: 32px; white-space: nowrap; }
  :global([data-panels="cards"]) .quality .seg button.on { background: none; }
  :global([data-panels="cards"]) .seg button.on::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    border-radius: inherit;
  }
  .quality button:focus-visible { outline: 2px solid var(--accent); }
  .bar .field:focus-within { outline: 2px solid var(--accent); outline-offset: 1px; }
  .quality button:disabled { cursor: default; opacity: .65; }
  .bar {
    margin: 16px 0 12px;
  }
  .bar .field {
    flex: 1;
    min-width: 0;
    padding: 0 12px;
    height: 40px;
    border-radius: 20px;
  }
  .field input {
    width: 100%;
    min-width: 0;
  }
  .bar .primary {
    white-space: nowrap;
  }
  .filters {
    gap: 8px 18px;
    flex-wrap: wrap;
    margin-bottom: 7px;
    font-size: 13px;
  }
  .fill { display: flex; align-items: center; flex-wrap: wrap; gap: 4px 12px; margin-top: 10px; }
  .fill .quiet { margin-left: -12px; max-width: 100%; white-space: normal; overflow-wrap: anywhere; }
  .fill small { margin: 0; }
  .filters label {
    gap: 6px;
    cursor: pointer;
  }
  input {
    accent-color: var(--accent);
  }
  small {
    display: block;
    color: var(--fg2);
    font-size: 12px;
    line-height: 1.5;
    margin-top: 4px;
  }
  .list {
    margin-top: 18px;
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 370px), 1fr));
    column-gap: 26px;
  }
  .item {
    min-width: 0;
    border-top: 1px solid var(--line);
    gap: 4px;
    padding: 10px 0;
    content-visibility: auto;
    contain-intrinsic-size: auto 83px;
  }
  .edit {
    flex: 1;
    min-width: 0;
    text-align: start;
    border: 0;
    background: none;
    color: inherit;
    cursor: pointer;
    padding: 0;
    font: inherit;
  }
  .edit:hover strong,
  .ok,
  .quiet {
    color: var(--accent);
  }
  .quiet {
    font-size: 13px;
    white-space: nowrap;
    padding: 6px;
  }
  .art {
    height: 62px;
    width: 46px;
    flex: none;
    display: block;
    overflow: hidden;
    border-radius: 7px;
    background: var(--field);
  }
  .art :global(.cv) {
    width: 100%;
    height: 100%;
    box-shadow: none;
  }
  .meta {
    min-width: 0;
  }
  .meta strong,
  .meta small {
    display: block;
    text-overflow: ellipsis;
    white-space: nowrap;
    overflow: hidden;
  }
  .status {
    margin-top: 12px;
    padding: 10px 14px;
    background: var(--sel);
    border-radius: 14px;
    overflow-wrap: anywhere;
  }
  progress {
    display: block;
    width: 100%;
    accent-color: var(--accent);
  }
  [role="alert"],
  .meta [role="alert"] {
    white-space: normal;
    overflow-wrap: anywhere;
    color: var(--danger);
  }
  @container (max-width:240px) {
    .item { flex-wrap: wrap; justify-content: flex-end; }
    .edit { flex-basis: 100%; }
  }
  @container (max-width:420px) {
    .bar {
      flex-wrap: wrap;
    }
    .bar .field {
      flex-basis: 150px;
    }
    .bar .primary {
      padding: 0 12px;
    }
    .filters {
      column-gap: 10px;
    }
    .art {
      width: 38px;
      height: 52px;
    }
  }
</style>
