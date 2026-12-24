<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { slide } from "svelte/transition";
  import { dialogFocus } from "../lib/dialog-focus";
  import { locale, t } from "../lib/i18n.svelte";
  import CoverEditor from "./CoverEditor.svelte";
  import { prepareCover, type Candidates, type CoverDraft } from "../lib/cover-art";
  import Icon from "./Icon.svelte";
  import { call, inTauri } from "../lib/bridge";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import Portal from "./Portal.svelte";
  import { pop, veil } from "../lib/transitions";
  import { prefs } from "../lib/prefs.svelte";
  import type { LibraryGame } from "../lib/host";
  import { SOURCES, fromNovel, introductions, plainText, workKey, type Candidate, type Source } from "../lib/metadata";
  import { enrich, enrichAllowed, linkWork, refreshPreview, searchWorks, unlink } from "../lib/metadata-link";
  import SettingsSeg from "./SettingsSeg.svelte";
  import type { Game } from "../lib/types";
  import { motionMs } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";

  let { game, onclose, initial, onapplied }: { game: Game; onclose: () => void; initial?: Candidates | undefined; onapplied?: () => void } = $props();
  const candidates = untrack(() => initial);
  let editing = $state(false);
  // Undefined keeps an existing override. Explicitly choosing the default clears it.
  let draft = $state.raw<CoverDraft | null | undefined>();
  let searchInput = $state<HTMLInputElement>();
  onMount(() => { if (!candidates) searchInput?.focus({ preventScroll: true }); });

  const key = $derived(workKey(game));
  const works = $derived(game.works ?? []);
  let source = $state<Source>(untrack(() => (candidates ? "vndb" : workKey(game)?.source ?? "vndb")));
  let note = $state("");
  let query = $state(untrack(() => game.vndb?.title || game.title));
  let title = $state(untrack(() => game.title));
  let selected = $state.raw<Candidate | null>(untrack(() => (game.vndb ? fromNovel(game.vndb) : null)));
  let results = $state.raw<Candidate[]>((candidates?.results ?? []).map(fromNovel));
  let more = $state(candidates?.more ?? false);
  let page = $state(candidates ? 1 : 0);
  let searched = $state(!!candidates);
  let activeQuery = untrack(() => query);
  let busy = $state(false);
  let saving = $state(false);
  let error = $state("");

  /** A search first lists its best few; after a pick only the choice stays. */
  const FIRST = 5;
  let expanded = $state(false);
  let collapsed = $state(false);
  const shown = $derived(
    collapsed && selected
      ? results.filter((vn) => vn.id === selected!.id)
      : expanded
        ? results
        : results.slice(0, FIRST),
  );

  function dismiss() {
    if (!saving) onclose();
  }

  let dialog = $state<HTMLElement>();
  $effect(() => nav.onBack(() => { dismiss(); return true; }, () => dialog));

  async function search(next = false) {
    if (!query.trim() || busy) return;
    busy = true;
    error = "";
    note = "";
    const text = next ? activeQuery : query.trim();
    const number = next ? page + 1 : 1;
    collapsed = false;
    if (!next) {
      results = [];
      selected = null;
      draft = undefined;
      more = false;
      searched = false;
      expanded = false;
    }
    try {
      const found = await searchWorks(source, text, number);
      results = next ? [...results, ...found.results] : found.results;
      more = found.more;
      page = number;
      activeQuery = text;
      searched = true;
      if (!next) selected = found.results.length === 1 ? found.results[0]! : null;
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
      saving = false;
    }
  }

  /** Another source starts a new search, which only a click sends. */
  function pickSource(next: Source) {
    if (busy || next === source) return;
    source = next;
    results = [];
    selected = null;
    draft = undefined;
    more = searched = expanded = collapsed = false;
    error = note = "";
  }

  async function save() {
    if (!selected || busy || !title.trim()) return;
    busy = true;
    saving = true;
    error = "";
    try {
      const novel = selected.novel;
      if (!novel) {
        await linkWork(game.id, selected, title.trim());
        enrichAllowed(game.id);
        onapplied?.();
        onclose();
        return;
      }
      const custom = draft ? await prepareCover(novel, draft) : null;
      const useDefault = draft === null;
      if (!inTauri) {
        const target = library.get(game.id);
        if (!target) return;
        if (target.vndb?.id !== novel.id) target.works = [];
        target.vndb = novel;
        target.title = title.trim();
        if (custom || useDefault) target.customCover = custom?.data ?? null;
        target.nsfw ||= custom?.adult ?? false;
        delete library.revealed[target.id];
        refreshPreview(target);
        target.coverUrl ??= selected.image?.thumbnail;
        target.nsfw ||= (selected.image?.sexual ?? 0) >= 1;
        enrichAllowed(target.id);
        onapplied?.();
        onclose();
        return;
      }
      const entry = await call<LibraryGame | null>("vndb_apply", {
        id: game.id, vn: selected.id, title: title.trim(), custom, useDefault, quality: prefs.coverQuality,
      }, null);
      if (!entry) throw Error(t("请在桌面启动器中使用 VNDB"));
      library.put(entry);
      delete library.revealed[game.id];
      enrichAllowed(game.id);
      onapplied?.();
      onclose();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
      saving = false;
    }
  }

  /** Runs a change to the present link; the dialog stays open to show it. */
  async function change(apply: () => Promise<void>) {
    busy = true;
    saving = true;
    error = note = "";
    try {
      await apply();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
      saving = false;
    }
  }
</script>

<svelte:window
  onkeydown={(e) => {
    if (!editing && e.key === "Escape" && !e.isComposing && !dialog?.inert) {
      e.preventDefault();
      e.stopPropagation();
      dismiss();
    }
  }}
/>

{#if editing && selected?.novel}
  <CoverEditor novel={selected.novel} draft={draft ?? null} onpick={(value) => (draft = value)} onclose={() => (editing = false)} />
{/if}
<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" transition:veil aria-label={t("关闭")} onclick={dismiss}></button>
  <div class="dialog" bind:this={dialog} transition:pop role="dialog" aria-modal="true" aria-labelledby="vndb-heading" {@attach dialogFocus}>
    <header class="head">
      <h2 id="vndb-heading">{t("作品资料")}</h2>
      <button type="button" class="icon-btn" aria-label={t("关闭")} onclick={dismiss} disabled={saving}>
        <Icon name="close" stroke={1.5} />
      </button>
    </header>

    <div class="body scroll">
      <SettingsSeg label={t("资料来源")} variant="sheet" value={source} onpick={pickSource}
        options={(["vndb", "nextmoe", "bangumi"] as const).map((value) => ({ value, label: SOURCES[value].name }))} />
      <form class="search-form" onsubmit={(e) => { e.preventDefault(); void search(); }}>
        <label class="field search-field">
          <Icon name="search" size={15} stroke={1.5} />
          <span class="sr">{t("名称或 {0} 链接", SOURCES[source].name)}</span>
          <input
            bind:this={searchInput}
            lang="ja"
            placeholder={t("名称或 {0} 链接", SOURCES[source].name)}
            bind:value={query}
            maxlength="200"
            disabled={busy}
          />
        </label>
        <button class="primary search-btn" disabled={busy || !query.trim()}>{t("搜索")}</button>
      </form>

      {#if key}
        <div class="linked-bar">
          <div class="links">
            <a class="ext-link mono" href={SOURCES[key.source].page(key.id)} target="_blank" rel="noreferrer">
              {SOURCES[key.source].name} · {key.id}
            </a>
            {#each works.filter((work) => work.source !== key.source) as work (work.source)}
              <span class="also">
                <a class="ext-link mono" href={SOURCES[work.source].page(work.id)} target="_blank" rel="noreferrer">
                  {SOURCES[work.source].name} · {work.id}
                </a>
                <button type="button" class="drop" disabled={busy} aria-label={t("移除 {0} 的资料", SOURCES[work.source].name)}
                  onclick={() => change(() => unlink(game.id, work.source))}><Icon name="close" size={12} stroke={1.6} /></button>
              </span>
            {/each}
          </div>
          <div class="linked-acts">
            {#if game.vndb}
              <button type="button" class="quiet sm" disabled={busy} onclick={() => { pickSource("vndb"); query = game.vndb!.id; void search(); }}>
                {t("刷新当前资料")}
              </button>
            {/if}
            <button type="button" class="quiet sm" disabled={busy} onclick={() => change(async () => {
              await enrich(game.id, ["nextmoe", "bangumi"]);
              if (!library.get(game.id)?.works?.length) note = t("没有找到更多资料");
            })}>
              {t("从 NextMoe 和 Bangumi 补充")}
            </button>
            <button type="button" class="quiet sm danger" disabled={busy} onclick={() => change(async () => {
              await unlink(game.id);
              onclose();
            })}>
              {t("解除关联")}
            </button>
          </div>
        </div>
      {/if}

      {#if busy}
        <p class="status-note" role="status">{t("正在获取资料…")}</p>
      {/if}
      {#if error}
        <p class="err-note" role="alert">{error}</p>
      {/if}
      {#if note}
        <p class="status-note" role="status">{note}</p>
      {/if}

      {#if shown.length > 0}
        <div class="results">
          {#each shown as vn (vn.id)}
            <button
              type="button"
              class="result"
              transition:slide={{ duration: motionMs("base") }}
              class:on={selected?.id === vn.id}
              disabled={busy}
              onclick={() => {
                if (selected?.id !== vn.id) draft = undefined;
                selected = vn;
                collapsed = true;
              }}
              aria-pressed={selected?.id === vn.id}
            >
              {#if vn.image}
                <span class="thumb">
                  <img
                    src={vn.image.thumbnail}
                    alt=""
                    class:blur={prefs.blurAdult && vn.image.sexual >= 1}
                    referrerpolicy="no-referrer"
                  />
                </span>
              {/if}
              <span class="info">
                <strong class="vn-title" lang={textLang(vn.title)}>{vn.title}</strong>
                {#if vn.translated}
                  <span class="vn-orig">{vn.translated}</span>
                {/if}
                <span class="vn-meta">
                  <span class="mono">{vn.source === "vndb" ? vn.id : `${SOURCES[vn.source].name} ${vn.id}`}</span>
                  <span>· {vn.released ?? "—"}</span>
                  {#if vn.developers.length}<span>· {vn.developers.map((d) => d.name).join(" / ")}</span>{/if}
                </span>
              </span>
            </button>
          {/each}
        </div>
      {/if}

      {#if searched && results.length === 0}
        <p class="empty-note">{t("没有找到作品")}</p>
      {/if}

      {#if (collapsed && selected) || (!expanded && results.length > FIRST) || more}
        <div class="list-acts">
          {#if collapsed && selected}
            <button type="button" class="quiet sm" disabled={busy} onclick={() => (collapsed = false)}>{t("更换作品")}</button>
          {:else if !expanded && results.length > FIRST}
            <button type="button" class="quiet sm" onclick={() => (expanded = true)}>{t("显示全部 {0} 个结果", results.length)}</button>
          {:else if more}
            <button type="button" class="quiet sm" disabled={busy} onclick={() => search(true)}>{t("加载更多")}</button>
          {/if}
        </div>
      {/if}

      {#if selected}
        {@const text = game.vndb?.id === selected.id && !searched ? introductions(game, locale(), prefs.sourceOrder)[0] : plainText(selected.intros.find((intro) => intro.lang.startsWith(locale()))?.text ?? selected.intros[0]?.text ?? "")}
        <section class="detail">
          {#if draft}
            <div class="preview" style:--ratio={draft.ratio}>
              <img src={draft.choice.image.thumbnail} alt="" referrerpolicy="no-referrer"
                style:width={100 / draft.box.w + "%"} style:height={100 / draft.box.h + "%"}
                style:translate={(-100 * draft.box.x) + "% " + (-100 * draft.box.y) + "%"}
                class:blur={prefs.blurAdult && draft.choice.image.sexual >= 1} />
            </div>
          {/if}
          <div class="detail-head">
            <h3 lang={textLang(selected.title)}>{selected.title}</h3>
            <a class="ext-link mono" href={SOURCES[selected.source].page(selected.id)} target="_blank" rel="noreferrer">
              {SOURCES[selected.source].name} · {selected.id}
            </a>
          </div>
          {#if selected.source !== "vndb"}
            <p class="mapped">{selected.vndb ? t("对应 VNDB 条目 {0}", selected.vndb)
              : game.vndb ? t("将补充到已关联的 VNDB 条目 {0}；如果是另一部作品，请先解除关联", game.vndb.id)
              : t("VNDB 没有这部作品，将以 {0} 编号关联", SOURCES[selected.source].name)}</p>
          {/if}
          {#if text?.text}
            <p class="description scroll">{text.text}</p>
          {/if}
          <div class="name-row">
            <label class="name-label">
              <span>{t("游戏库显示名称")}</span>
              <span class="field name-field">
                <input lang={textLang(title)} bind:value={title} disabled={busy} />
              </span>
            </label>
            <button
              type="button"
              class="quiet sm"
              disabled={busy}
              onclick={() => (title = selected!.title)}
            >
              {t("使用作品原名")}
            </button>
          </div>
        </section>
      {/if}
    </div>

    <footer class="foot">
      {#if selected?.novel}
        <button type="button" class="quiet art" disabled={busy} onclick={() => editing = true}>{t("选择封面")}</button>
      {/if}
      <button type="button" class="quiet" onclick={dismiss} disabled={saving}>{t("关闭")}</button>
      {#if selected}
        <button type="button" class="primary" disabled={busy || !title.trim()} onclick={save}>{t("应用资料")}</button>
      {/if}
    </footer>
  </div>
</div>
</Portal>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: grid;
    place-items: center;
    padding: 20px;
  }
  .scrim {
    all: unset;
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.44);
  }
  .dialog {
    position: relative;
    width: min(680px, calc(100vw - 32px));
    max-height: min(84vh, 760px);
    display: flex;
    flex-direction: column;
    background: var(--pop);
    color: var(--fg);
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 28px 76px rgba(0, 0, 0, 0.28), 0 2px 8px rgba(0, 0, 0, 0.08);
    overflow: hidden;
  }
  .head {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 18px 16px 14px 24px;
    border-bottom: 1px solid var(--line);
  }
  h2 {
    margin: 0;
    font-size: 17px;
    line-height: 1.35;
    font-weight: 600;
  }
  .body {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
    padding: 18px 24px 22px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .search-form {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .search-field {
    flex: 1;
    min-width: 0;
    height: 38px;
    padding: 0 12px;
    border-radius: 10px;
  }
  .search-field:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .search-field input {
    font-size: 13.5px;
  }
  .search-btn {
    height: 38px;
    padding: 0 18px;
    white-space: nowrap;
  }
  .linked-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 12px;
    border-radius: 10px;
    background: var(--field);
  }
  .links { display: flex; align-items: center; flex-wrap: wrap; gap: 4px 14px; }
  .also { display: inline-flex; align-items: center; gap: 2px; }
  .drop {
    all: unset;
    display: grid;
    place-items: center;
    width: 24px;
    height: 24px;
    border-radius: 50%;
    color: var(--fg3);
    cursor: pointer;
  }
  .drop:hover { background: var(--hover); color: var(--fg); }
  .drop:focus-visible { outline: 2px solid var(--accent); }
  .mapped { margin: 0; font-size: 12px; color: var(--fg3); }
  .linked-acts {
    flex-wrap: wrap;
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .ext-link {
    color: var(--fg2);
    text-decoration: none;
    font-size: 12px;
  }
  .ext-link:hover {
    color: var(--fg);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .status-note,
  .err-note,
  .empty-note {
    margin: 0;
    font-size: 13px;
    line-height: 1.5;
  }
  .status-note {
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    color: var(--fg2);
  }
  .err-note {
    padding: 10px 12px;
    border-radius: 10px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
  }
  .empty-note {
    padding: 18px 0;
    text-align: center;
    color: var(--fg3);
  }
  .results {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .result {
    all: unset;
    box-sizing: border-box;
    width: 100%;
    text-align: left;
    display: flex;
    align-items: flex-start;
    gap: 14px;
    padding: 10px 12px;
    border-radius: 11px;
    background: var(--field);
    color: var(--fg);
    cursor: pointer;
    transition: background-color var(--motion-fast) ease, box-shadow var(--motion-fast) ease;
  }
  .result:hover:not(:disabled) {
    background: var(--sel);
  }
  .result.on {
    background: color-mix(in srgb, var(--accent) 9%, var(--field));
    box-shadow: inset 0 0 0 1.5px var(--accent);
  }
  .result:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .thumb {
    flex: 0 0 auto;
    width: 52px;
    aspect-ratio: 5 / 7;
    border-radius: 5px;
    overflow: hidden;
    background: var(--sel);
    box-shadow: 0 0 0 1px var(--line);
  }
  .thumb img {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .blur {
    filter: blur(10px);
    transform: scale(1.2);
  }
  .info {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
    padding-top: 2px;
  }
  .vn-title {
    font-size: 14px;
    font-weight: 600;
    line-height: 1.35;
    color: var(--fg);
  }
  .vn-orig {
    font-size: 12.5px;
    line-height: 1.4;
    color: var(--fg2);
  }
  .vn-meta {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin-top: 2px;
    font-size: 12px;
    color: var(--fg3);
  }
  .list-acts {
    display: flex;
    justify-content: flex-start;
  }
  .detail {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px;
    border-radius: 12px;
    background: var(--field);
  }
  .detail-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
  }
  h3 {
    margin: 0;
    font-size: 15px;
    font-weight: 600;
    line-height: 1.35;
  }
  .description {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.6;
    color: var(--fg2);
    white-space: pre-wrap;
    max-height: 140px;
    overflow: auto;
  }
  .name-row {
    display: flex;
    align-items: flex-end;
    flex-wrap: wrap;
    gap: 8px;
    padding-top: 4px;
    border-top: 1px solid var(--line);
  }
  .name-label {
    flex: 1 1 220px;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
  }
  .name-field {
    height: 36px;
    padding: 0 11px;
    border-radius: 9px;
    background: var(--pop);
    border: 1px solid var(--line);
  }
  .name-field:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .name-field input {
    font-size: 13.5px;
  }
  .quiet.sm {
    height: 32px;
    padding: 0 12px;
    border-radius: 16px;
    display: inline-flex;
    align-items: center;
    font-size: 12.5px;
    white-space: nowrap;
  }
  .quiet.danger {
    color: var(--danger);
  }
  .foot {
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 8px;
    padding: 14px 24px 18px;
    border-top: 1px solid var(--line);
  }
  .foot .quiet {
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    display: inline-flex;
    align-items: center;
  }
  .preview {
    position: relative;
    overflow: hidden;
    align-self: center;
    aspect-ratio: var(--ratio);
    width: min(100%, 140px * var(--ratio));
    border-radius: 8px;
  }
  .preview img { position: absolute; inset: 0 auto auto 0; max-width: none; }
  .foot .art { margin-right: auto; color: var(--accent); }
  .foot { flex-wrap: wrap; }
  .foot .primary {
    height: 36px;
    padding: 0 20px;
    border-radius: 18px;
  }
  @media (max-width: 420px) {
    .body { padding: 14px; }
    .foot { padding: 12px; gap: 4px; }
    .foot .quiet, .foot .primary { padding: 0 10px; }
  }
</style>
