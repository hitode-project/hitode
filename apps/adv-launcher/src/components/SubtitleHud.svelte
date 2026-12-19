<script lang="ts">
  import { tick, untrack } from "svelte";
  import { onHostEvent } from "../lib/bridge";
  import { loadGameSetup, saveGameSetup } from "../lib/fake-settings";
  import { globalVocabulary, mergeTables } from "../lib/glossary";
  import type { Novel } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import type { SubtitleAction } from "../lib/key-layouts";
  import { region } from "../lib/overlay";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import type { Area } from "../lib/screen.svelte";
  import { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import { remember, type Dialogue } from "../lib/subtitles";
  import {
    clearTranslationContext, switchTranslationProfile, translationConfig, translationError,
    translationStream, translationTarget, type TranslationConfig, type Vocabulary,
  } from "../lib/translation";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import SubtitleAppearance from "./SubtitleAppearance.svelte";
  import SubtitleBar from "./SubtitleBar.svelte";
  import SubtitleGlossary from "./SubtitleGlossary.svelte";
  import SubtitleSources from "./SubtitleSources.svelte";
  import TranslationProfileSelect from "./TranslationProfileSelect.svelte";

  interface Props {
    gameId: string;
    work: Novel | null | undefined;
    codepage: number;
    panel: boolean;
    playing: boolean;
    compact: boolean;
    frame: Area | undefined;
    inset: number;
    onopen: () => void;
    onback: (() => void) | undefined;
    onresume: () => void;
  }
  let { gameId, work, codepage, panel, playing, compact, frame, inset, onopen, onback, onresume }: Props = $props();

  type Tab = "text" | "streams" | "vocabulary" | "style";
  const reader = untrack(() => new SubtitleReader(gameId, codepage));
  let enabled = $state(false);
  let hidden = $state(false);
  let automatic = $state(false);
  let error = $state("");
  let tab = $state<Tab>("text");
  let reviewing = $state(false);
  let selected = $state<Dialogue>();
  let service = $state.raw<TranslationConfig>();
  const tabs = $derived<{ value: Tab; label: string }[]>([
    { value: "text", label: t("字幕") },
    ...(enabled ? [{ value: "streams" as const, label: t("文本来源") }] : []),
    ...(service?.model ? [{ value: "vocabulary" as const, label: t("词表") }] : []),
    { value: "style", label: t("外观") },
  ]);
  function pickTab(next: Tab) {
    tab = next;
    reviewing = false;
    selected = undefined;
  }
  $effect(() => {
    if (!panel || !tabs.some(t => t.value === tab)) pickTab("text");
  });

  let switching = $state(false);
  const target = $derived(service && translationTarget(service.target));
  let glossary = $state<SubtitleGlossary>();
  let vocabulary = $derived.by((): Vocabulary | undefined => {
    if (!target) return;
    const tables = loadGameSetup(gameId, codepage).vocabulary;
    return tables && Object.hasOwn(tables, target.id) ? tables[target.id] : { terms: "", names: "" };
  });
  const instructions = $derived.by(() => {
    if (!target || !vocabulary) return;
    const { terms, names } = vocabulary.inherit === false ? vocabulary : mergeTables(vocabulary, globalVocabulary(target.id));
    return { target: target.id, terms, names };
  });

  function saveVocabulary(next: Vocabulary) {
    if (!target) return;
    const setup = loadGameSetup(gameId, codepage);
    setup.vocabulary = { ...setup.vocabulary, [target.id]: next };
    saveGameSetup(gameId, setup);
    vocabulary = next;
  }

  function applyConfig(next: TranslationConfig) {
    if (service && next.revision <= service.revision) return;
    automatic = false;
    error = "";
    service = next;
  }
  async function switchProfile(id: string) {
    switching = true;
    try {
      const next = await switchTranslationProfile(id);
      if (enabled) applyConfig(next);
    } catch (reason) {
      if (enabled) error = translationError(reason);
    } finally {
      switching = false;
    }
  }

  // Display fragments immediately. Only retire a line to the scrollback
  // once it has settled or received a complete translation.
  const history = $state<Dialogue[]>([]);
  let live = $state<Dialogue>();
  let readyAt = 0;
  let pending = $state<Dialogue>();
  let failed = $state<Dialogue>();
  let partial = $state("");
  let problem = $state("");
  let stream = $state.raw<ReturnType<typeof translationStream>>();
  const current = $derived.by((): Dialogue | undefined => {
    if (tab !== "streams") return selected ?? live;
    const preview = reader.reading;
    if (preview?.source === live?.source && preview?.text === live?.text) return live;
    return preview && { text: preview.text, source: preview.source, translation: "" };
  });
  const translation = $derived(live && pending === live && partial ? partial : live?.translation ?? "");

  $effect.pre(() => {
    // While choosing, show the combined preview without buying translations
    // or putting each intermediate source choice in the dialogue history.
    if (tab === "streams" && enabled) return;
    const next = reader.reading;
    untrack(() => {
      if (live && next && live.text === next.text && live.source === next.source) return;
      if (live && (live.translation || performance.now() >= readyAt)) remember(history, live);
      readyAt = next?.readyAt ?? 0;
      live = next && { text: next.text, source: next.source, translation: "" };
    });
  });

  $effect(() => {
    if (!enabled) return;
    let connected = true;
    const stopReader = untrack(() => reader.connect(reason => { error = reason; enabled = false; }));
    const changed = onHostEvent<TranslationConfig>("translation-config-changed", applyConfig);
    void translationConfig().then(
      config => { if (connected) applyConfig(config); },
      reason => { if (connected) error = translationError(reason); },
    );
    const client = translationStream((value, message, done) => {
      if (!pending) return;
      if (!done) {
        partial = value;
        return;
      }
      if (message) {
        failed = pending;
        problem = message;
      } else {
        pending.translation = value;
        pending.language = target?.lang ?? "";
      }
      pending = undefined;
      partial = "";
    });
    stream = client;
    return () => {
      connected = false;
      changed();
      stopReader();
      client.close();
      stream = service = undefined;
      hidden = automatic = false;
    };
  });

  function request(item?: Dialogue, manual = false) {
    partial = problem = "";
    failed = undefined;
    pending = item;
    if (!item || !service || !instructions) {
      stream?.submit();
      return;
    }
    const mode = item !== live ? "history" : manual && item.translation ? "retry" : "normal";
    stream?.submit({
      text: item.text, readyAt: manual ? 0 : readyAt, revision: service.revision, instructions,
    }, mode);
  }

  let previousInstructions: typeof instructions;
  // Subscribe to input identity only. An incoming token or editing a draft
  // must never be treated as a new request.
  $effect.pre(() => {
    const item = live;
    const active = automatic && enabled && !reader.skipping && stream && service?.model && instructions;
    const context = instructions;
    untrack(() => {
      if (item && context !== previousInstructions) item.translation = "";
      previousInstructions = context;
      request(active ? item : undefined);
    });
  });
  async function clearContext() {
    if (!service) return;
    request();
    try {
      await clearTranslationContext(service.revision);
      notice = t("已清空翻译上下文");
    } catch (reason) {
      error = translationError(reason);
    }
  }

  function review() {
    reviewing = !reviewing;
    selected = reviewing ? history[0] : undefined;
  }

  export function shortcut(action: SubtitleAction) {
    if (action === "subtitle-history") {
      onopen();
      reviewing = true;
      selected = history[0];
    } else if (action === "subtitle-hide" && enabled) {
      hidden = !hidden;
    } else if (action === "subtitle-translate" && live && service?.model) {
      hidden = false;
      request(live, true);
    } else onopen();
  }

  let original = $state<HTMLElement>();
  let translated = $state<HTMLElement>();
  let notice = $state("");
  function selectText() {
    if (original) window.getSelection()?.selectAllChildren(original);
  }
  async function copyText(element: HTMLElement | undefined) {
    if (!element) return;
    try {
      await navigator.clipboard.writeText(element.innerText);
      notice = t("已复制");
    } catch {
      window.getSelection()?.selectAllChildren(element);
      notice = t("无法写入剪贴板，请手动复制");
    }
  }
  async function addTerm() {
    const selection = window.getSelection();
    const word = selection?.rangeCount && original?.contains(selection.getRangeAt(0).commonAncestorContainer)
      ? selection.toString().trim() : "";
    if (!word || word.includes("\n")) {
      notice = t("请先选中原文中的词语。");
      return;
    }
    pickTab("vocabulary");
    await tick();
    await glossary?.addTerm(word);
  }
  $effect(() => {
    if (!notice) return;
    const timer = setTimeout(() => (notice = ""), 2200);
    return () => clearTimeout(timer);
  });
</script>

{#if panel}
  <div class="panel" role="dialog" aria-modal="true" aria-label={t("字幕与翻译")}>
    <header>
      {#if onback}
        <button class="quiet back" onclick={onback}><Icon name="chevron-left" />{t("返回")}</button>
      {/if}
      <h2>{t("字幕与翻译")}</h2>
      <div data-pad-tabs>
        <SettingsSeg label={t("字幕与翻译")} value={tab} onpick={pickTab} options={tabs} />
      </div>
      <button class="primary" data-pad-default onclick={onresume}>{t("继续")}</button>
    </header>
    {#if tab === "style"}
      <div class="inner scroll"><SubtitleAppearance {target} /></div>
    {:else if tab !== "vocabulary"}
      <div class="body">
        <section class="reading scroll">
          <div class="heading">
            <Icon name="captions" />{t("日语原文")}
            <span>{current?.source ?? ""}</span>
            {#if tab === "text" && (live || history.length)}
              <button class="quiet" onclick={review} aria-pressed={reviewing}>
                <Icon name="clock" />{reviewing ? t("返回当前") : t("回看")}
              </button>
            {/if}
          </div>
          {#if current}
            <p class="original" lang="ja" bind:this={original}>{current.text}</p>
            {#if pending === current}
              {#if partial}
                <p class="original translated" lang={target?.lang}>{partial}</p>
              {:else}
                <p class="hint">{t("翻译中…")}</p>
              {/if}
            {:else if current.translation}
              <p class="original translated" lang={current.language} bind:this={translated}>{current.translation}</p>
            {/if}
            {#if failed === current}<p class="error" role="alert">{problem}</p>{/if}
            <div class="actions">
              {#if service?.model && tab !== "streams"}
                <button class="secondary" disabled={!!pending || switching} onclick={() => request(current, true)}>
                  {current.translation || failed === current ? t("重新翻译") : t("翻译本句")}
                </button>
              {/if}
              <button class="quiet" onclick={selectText}>{t("选中原文")}</button>
              <button class="quiet" onclick={() => copyText(original)}>{t("复制")}</button>
              {#if current.translation && pending !== current}
                <button class="quiet" onclick={() => copyText(translated)}>{t("复制译文")}</button>
              {/if}
              {#if service?.model}
                <button class="quiet" onpointerdown={e => e.preventDefault()} onclick={addTerm}>{t("加入术语表")}</button>
              {/if}
            </div>
            {#if notice}<p class="hint" role="status">{notice}</p>{/if}
          {:else}
            <p class="empty">{enabled ? t("等待游戏文字…") : t("开启字幕后，继续游戏即可查看原文。")}</p>
          {/if}
        </section>
        <section class="controls scroll">
          {#if tab === "streams"}
            <SubtitleSources {reader} />
          {:else if reviewing}
            <div class="heading">{t("本局回看")}<span>{history.length}</span></div>
            {#if !history.length}<p class="empty">{t("暂无历史对话。")}</p>{/if}
            {#each history as entry (entry)}
              <button class="quiet entry" aria-pressed={entry === selected} onclick={() => selected = entry}>
                <span lang="ja">{entry.text}</span>
                {#if entry.translation}<span lang={entry.language}>{entry.translation}</span>{/if}
              </button>
            {/each}
          {:else}
            <div class="row">
              {t("日语字幕")}
              <SettingsSwitch label={t("日语字幕")} checked={enabled} onchange={value => { error = ""; enabled = value; }} />
            </div>
            {#if enabled && service?.model}
              <div class="row">
                {t("自动翻译")}
                <SettingsSwitch label={t("自动翻译")} checked={automatic} onchange={value => automatic = value} />
              </div>
              <div class="row">
                {t("仅显示译文")}
                <SettingsSwitch label={t("仅显示译文")} checked={!!prefs.subtitleStyle.translationOnly}
                  onchange={value => { prefs.subtitleStyle.translationOnly = value; savePrefs(); }} />
              </div>
              {#if service.profiles.length > 1}
                <TranslationProfileSelect config={service} disabled={switching} onpick={switchProfile} />
              {/if}
              <p class="hint">{service.model} · {target?.label}<br />{service.contextTurns
                ? t("翻译时，当前原文、近期对话和词表会发送至 {0}。", service.baseUrl)
                : t("翻译时，当前原文和词表会发送至 {0}。", service.baseUrl)}</p>
            {:else if enabled && service}
              <p class="hint">{t("请先在设置的「字幕与翻译」中配置翻译服务。")}</p>
            {/if}
            {#if enabled}
              <div class="actions">
                <button class="quiet" onclick={() => hidden = !hidden}>
                  <Icon name={hidden ? "eye" : "eye-off"} />{hidden ? t("显示字幕") : t("隐藏字幕")}
                </button>
                {#if service?.model}
                  <button class="quiet" onclick={clearContext}>{t("清空上下文")}</button>
                {/if}
              </div>
            {/if}
            {#if error || reader.error}<p class="error" role="alert">{error || reader.error}</p>{/if}
          {/if}
        </section>
      </div>
    {/if}
    <!-- Keep drafts while browsing sources or selecting a word. -->
    {#if service?.model && target && vocabulary}
      <div class="inner scroll" hidden={tab !== "vocabulary"}>
        {#key target.id}
          <SubtitleGlossary bind:this={glossary} {target} {work} local={vocabulary} onsave={saveVocabulary} />
        {/key}
      </div>
    {/if}
  </div>
{:else if enabled && playing}
  {#if hidden}
    <button class="restore icon-btn" aria-label={t("显示字幕")} onclick={() => hidden = false} {@attach region}>
      <Icon name="eye" size={19} />
    </button>
  {:else}
    <SubtitleBar text={live?.text ?? ""} {frame} {inset} {compact} {onopen} {translation}
      problem={live && failed === live ? problem : ""} {target} />
  {/if}
{/if}

<style>
  .panel {
    position: absolute;
    top: max(12px, var(--safe-top));
    bottom: max(12px, var(--safe-bottom));
    margin-block: auto;
    width: min(780px, calc(100% - 32px - 2 * max(var(--safe-left), var(--safe-right))));
    height: max-content;
    max-height: calc(100% - max(12px, var(--safe-top)) - max(12px, var(--safe-bottom)));
    display: flex;
    flex-direction: column;
    border-radius: 18px;
    background: var(--panel);
    color: var(--fg);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.4);
    overflow: hidden;
    font-size: 14px;
  }
  :global(:root[data-input="pad"]) .panel {
    bottom: calc(var(--safe-bottom) + 52px);
    max-height: calc(100% - max(12px, var(--safe-top)) - var(--safe-bottom) - 52px);
  }
  header, .row, .heading, .actions, .quiet { display: flex; align-items: center; gap: 6px; }
  header { flex: none; padding: 10px 16px; border-bottom: 1px solid var(--line); }
  h2 { font-size: 16px; font-weight: 600; padding-right: 8px; white-space: nowrap; }
  h2, p { margin: 0; }
  .quiet { color: var(--accent); padding: 0 6px; font-size: 13px; min-height: 40px; box-sizing: border-box; }
  .back { gap: 2px; padding-left: 0; }
  [data-pad-tabs] { margin-left: auto; min-width: 0; overflow-x: auto; scrollbar-width: none; }
  [data-pad-tabs] :global(button) { min-height: 40px; }
  .inner { padding: 12px 18px; overflow: auto; }
  .body { display: grid; grid-template-columns: 1.08fr 1fr; min-height: 0; }
  .reading, .controls { min-width: 0; padding: 16px; overflow-y: auto; }
  .reading { background: var(--field); display: flex; flex-direction: column; gap: 12px; }
  .reading > * { flex-shrink: 0; }
  .heading { font-weight: 600; min-height: 34px; white-space: nowrap; }
  .heading span, .hint, .error { font-size: 12px; color: var(--fg3); font-weight: 400; }
  .heading span { flex: 1; overflow: hidden; text-overflow: ellipsis; }
  .empty { color: var(--fg2); line-height: 1.6; margin: auto 0; }
  .original { white-space: pre-wrap; text-wrap: balance; font-size: clamp(16px, 2.5vmin, 21px);
    line-height: 1.55; overflow-wrap: anywhere; user-select: text; -webkit-user-select: text; }
  .translated { color: var(--accent); }
  .hint, .error { margin: 6px 0; line-height: 1.45; overflow-wrap: anywhere; }
  .error { color: var(--danger); }
  .reading .actions { margin-top: auto; }
  .actions { flex-wrap: wrap; gap: 2px; }
  .actions button { white-space: nowrap; }
  .row { justify-content: space-between; min-height: 44px; container-type: inline-size; }
  .row :global(.sw)::before { content: ""; position: absolute; width: 100cqw; right: 0; top: -9px; bottom: -9px; }
  .secondary { background: var(--panel); font-size: 13px; padding-inline: 12px; margin-right: 3px; }
  .entry { display: grid; width: 100%; text-align: left; padding: 10px; border-radius: 10px; color: var(--fg); overflow-wrap: anywhere; }
  .entry span + span { color: var(--fg2); }
  .entry[aria-pressed="true"] { background: color-mix(in srgb, var(--accent) 12%, transparent); color: var(--accent); }
  .restore { position: absolute; top: max(12px, var(--safe-top)); left: 50%; transform: translateX(-50%);
    pointer-events: auto; width: 44px; height: 44px; border-radius: 50%; background: #111824ad; color: #fff; }
  @media (max-height: 540px) {
    .panel { font-size: 13px; }
    header { padding: 4px 12px; }
    .reading, .controls { padding: 8px 14px; gap: 6px; }
  }
  @media (max-width: 800px) { h2 { display: none; } }
  @media (max-width: 520px) {
    .body { grid-template-columns: 1fr; overflow-y: auto; }
    .reading, .controls { overflow: visible; }
    header { flex-wrap: wrap; justify-content: space-between; }
    [data-pad-tabs] { order: 1; margin: 0 auto; max-width: 100%; }
  }
</style>
