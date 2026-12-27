<script lang="ts">
  import { expand } from "../lib/transitions";
  import { onMount, untrack } from "svelte";
  import { device } from "../lib/device.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import { library } from "../lib/library.svelte";
  import { readCovers, upscaleBytes, type CoverAction, type CoverStorage } from "../lib/cover-storage";
  import type { ActiveFilter } from "../lib/cover-upscale-policy";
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
  let usage = $state<CoverStorage>();
  let expanded = $state(false);
  let notice = $state("");
  let readFailed = $state(false);
  const filterLabels = $derived<Record<ActiveFilter, string>>({
    anime4k: "Anime4K", cunny: "CuNNy", artcnn: "ArtCNN", k7: "k7_modernAnime",
    "fdat-denoise": t("JaNai V3 去噪"), "fdat-detail": t("JaNai V3 细节"),
  });
  const filters = $derived(Object.keys(filterLabels) as ActiveFilter[]);
  const cached = $derived(usage ? upscaleBytes(usage) : 0);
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
  const bytes = $derived(usage ? usage.originalBytes + usage.unusedBytes + cached : 0);
  let disposed = false;
  let fillController: AbortController | null = null;
  function stop() {
    stopping = true;
    fillController?.abort();
  }
  $effect(() => {
    void [prefs.coverFilter, prefs.filter, prefs.coverUpscaleThreshold];
    untrack(() => void storage());
  });
  onMount(() => {
    return () => {
      disposed = true;
      fillController?.abort();
    };
  });
  let measurement = 0;
  let clearing = $state(false);
  async function storage(action: CoverAction = "measure") {
    const serial = ++measurement;
    cleaning = true;
    if (action !== "measure") clearing = true;
    notice = "";
    readFailed = false;
    try {
      const result = await readCovers(action);
      if (serial !== measurement) return;
      usage = result;
      if (action !== "measure") notice = t("已完成清理，释放 {0}。", storageSize(result.freed));
    } catch {
      if (serial === measurement) {
        usage = undefined;
        readFailed = true;
      }
    } finally {
      if (action !== "measure") clearing = false;
      if (serial === measurement) cleaning = false;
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
      if (!disposed) await storage();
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
    if (!disposed) await storage();
  }
  function finish(game: Game) {
    if (outcomes[game.id]) outcomes[game.id] = { state: "done" };
    void storage();
  }
</script>

<div class="manager">
  <section class="storage" aria-label={t("封面存储")}>
    {#if !usage}
      <strong>{t("封面存储")}</strong>
      {#if readFailed}
        <div role="alert">
          <small>{t("无法管理封面缓存，请重试。")}</small>
          <button class="quiet" onclick={() => storage()}>{t("重试")}</button>
        </div>
      {:else}
        <small role="status">{t("正在计算大小…")}</small>
      {/if}
    {:else}
      <div class="summary totals">
        <strong>{t("封面存储")} · {storageSize(bytes)}</strong>
        <small>{t("原图 {0} · 超分缓存 {1} · 未关联文件 {2}", storageSize(usage.originalBytes), storageSize(cached), storageSize(usage.unusedBytes))}</small>
        <button class="quiet" disabled={running || cleaning || !usage.reclaimable} onclick={() => storage("smart")}>
          {t("智能清理")} {storageSize(usage.reclaimable)}
        </button>
      </div>
      <small>{t("智能清理会移除未关联文件和多余的超分图，保留游戏和归档的原图。")}</small>
      <button class="disclosure" aria-expanded={expanded} onclick={() => (expanded = !expanded)}>
        {t("管理超分缓存")}<Icon name={expanded ? "chevron-up" : "chevron-down"} size={14} />
      </button>
      {#if expanded}
        <div class="models" transition:expand>
          {#each filters as filter}
            {@const size = usage?.filters[filter] ?? 0}
            {#if size > 0}
              <div class="model">
                <span>{filterLabels[filter]}{#if effectiveCoverFilter(prefs.coverFilter, prefs.filter) === filter}
                  <small>{t("当前模型")}</small>{/if}</span>
                <span class="size">{storageSize(size)}</span>
                <button class="quiet" disabled={running || cleaning} aria-label={t("清理 {0} 缓存", filterLabels[filter])}
                  onclick={() => storage({ filter })}>{t("清理")}</button>
              </div>
            {/if}
          {/each}
          <div class="summary">
            <small>{cached ? t("清理后，查看大图时会按需重新生成。") : t("无缓存")}</small>
            <button class="quiet" disabled={running || cleaning || !cached}
              onclick={() => storage("all")}>{t("清空超分缓存")} {storageSize(cached)}</button>
          </div>
          {#if usage?.modelBytes}<small>{t("模型文件另占 {0}，可在存储中清除。", storageSize(usage.modelBytes))}</small>{/if}
        </div>
      {/if}
      {#if clearing || notice}<small role="status">{clearing ? t("正在清除…") : notice}</small>{/if}
    {/if}
  </section>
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
      value={device.windowsNative ? effectiveCoverFilter(prefs.coverFilter, prefs.filter) : prefs.coverFilter}
      inherit={device.windowsNative ? undefined : prefs.filter}
      coverModels
      disabled={clearing}
      onpick={(value) => setPref("coverFilter", value)}
    />
  </div>
  <div class="quality" class:disabled={thresholdDisabled || clearing}>
    <strong>{t("自动超分阈值")}</strong>
    <div class="seg" role="group" aria-label={t("自动超分阈值")} {@attach segGlide}>
      {#each thresholds as [value, label]}
        <button class:on={prefs.coverUpscaleThreshold === value} aria-pressed={prefs.coverUpscaleThreshold === value}
          disabled={thresholdDisabled || clearing} onclick={() => setPref("coverUpscaleThreshold", value)}>{value === "all" ? t(label) : label}</button>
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
          disabled={running || cleaning}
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
        {#if !workKey(game)}<button class="quiet" disabled={running || cleaning} onclick={() => (linkingId = game.id)}
            >{result?.candidates ? t("确认作品") : t("关联")}</button
          >{/if}
        <button class="quiet" disabled={running || cleaning} onclick={() => (editingId = game.id)}>{t("选图")}</button>
      </div>
    {:else}<p>{t("没有找到作品")}</p>{/each}
  </div>
</div>
{#if editing}<CoverEditor
    game={editing}
    oncachechange={() => { if (!disposed) void storage(); }}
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
  .storage {
    padding-bottom: 8px;
    border-bottom: 1px solid var(--line);
    font-variant-numeric: tabular-nums;
  }
  .disclosure {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 0;
    background: none;
    border: none;
    color: var(--accent);
    font: inherit;
    font-size: 13px;
    cursor: pointer;
  }
  .summary.totals {
    display: grid;
    grid-template-columns: 1fr auto;
    align-items: center;
    column-gap: 10px;
  }
  .totals button { grid-area: 1 / 2 / 3; }
  .totals small { grid-column: 1; }
  .storage button { min-height: 40px; }
  .storage button:disabled { color: var(--fg3); }
  .storage small { overflow-wrap: anywhere; }
  .summary small { flex: 1 1 120px; margin: 0; }
  @container (max-width: 520px) {
    .totals button { grid-row: 1; }
    .totals small { grid-column: 1 / -1; margin-top: 6px; }
    .storage button { min-height: 44px; }
    .models .summary { padding-top: 6px; border-top: 1px solid var(--line); }
  }
  @container (max-width: 270px) {
    .summary.totals { display: flex; flex-direction: column; align-items: flex-start; gap: 6px; }
    .totals small { flex: none; margin: 0; }
  }
  .models { padding: 0 0 8px; }
  .model {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto auto;
    align-items: center;
    gap: 12px;
    border-top: 1px solid var(--line);
    font-size: 13px;
    overflow-wrap: anywhere;
  }
  .model small { display: inline-block; margin-inline-start: 6px; color: var(--accent); white-space: nowrap; }
  .size { color: var(--fg2); }
  .summary {
    row-gap: 0;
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
