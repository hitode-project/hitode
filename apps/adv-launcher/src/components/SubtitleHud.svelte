<script lang="ts">
  import { tick, untrack } from "svelte";
  import { card } from "../lib/anki";
  import { call, commandQueue, inTauri, onHostEvent, subscribeHost } from "../lib/bridge";
  import { loadGameSetup, saveGameSetup } from "../lib/fake-settings";
  import { dateEdits, globalVocabulary, mergeTables, original as entryKey } from "../lib/glossary";
  import type { Linked } from "../lib/metadata";
  import { device } from "../lib/device.svelte";
  import { addCard, ankiSupported, dictionaries, loadDictionaries, lookUp } from "../lib/dictionaries.svelte";
  import { characterAt, wordStart, type Lookup, type Word } from "../lib/dictionary";
  import { t } from "../lib/i18n.svelte";
  import { MAC_SHORTCUTS, type SubtitleAction } from "../lib/key-layouts";
  import { modal, region } from "../lib/overlay";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import type { Area } from "../lib/screen.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import { endsDialogue, originalLang, remember, surroundings, type Dialogue, type Reading } from "../lib/subtitles";
  import {
    clearTranslationContext, switchTranslationProfile, translationConfig, translationError,
    translationStream, translationTarget, type TranslationConfig, type Usage, type Vocabulary,
  } from "../lib/translation";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import SubtitleAppearance from "./SubtitleAppearance.svelte";
  import SubtitleBar from "./SubtitleBar.svelte";
  import SubtitleGlossary from "./SubtitleGlossary.svelte";
  import SubtitleSources from "./SubtitleSources.svelte";
  import TranslationService from "./TranslationService.svelte";
  import TranslationProfileSelect from "./TranslationProfileSelect.svelte";
  import WordLookup from "./WordLookup.svelte";
  import MarkedText from "./MarkedText.svelte";

  interface Props {
    gameId: string;
    game?: (Linked & { title: string }) | null | undefined;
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
  let { gameId, game, codepage, panel, playing, compact, frame, inset, onopen, onback, onresume }: Props = $props();

  type Tab = "text" | "streams" | "vocabulary" | "style";
  const touch = $derived(device.touch || device.phone);
  const reader = untrack(() => new SubtitleReader(gameId, codepage));
  let enabled = $state(untrack(() => !!reader.options.enabled));
  let trial = $state.raw<Map<string, string>>();
  let hidden = $state(false);
  let automatic = $state(false);
  let configuring = $state(false);
  let blocked = $state("");
  // What an account error or a new connection paused, until the player resumes it.
  let interrupted = $state.raw<{ always: boolean }>();
  let usage = $state<Usage>({ requests: 0, reported: 0, tokens: 0 });
  let service = $state.raw<TranslationConfig>();
  const always = $derived(!!service?.activationId && reader.options.autoService === service.activationId);
  let error = $state("");
  let tab = $state<Tab>("text");
  const choosing = $derived(tab === "streams");
  const needsConfirmation = $derived(automatic && reader.needsConfirmation);
  let draft = $state.raw<string[]>();
  const previewSources = $derived.by(() => {
    if (draft) return draft;
    if (needsConfirmation && (!reader.selected.length || reader.selected.includes("")) && reader.preferred) {
      return [reader.preferred];
    }
    return reader.selected;
  });
  let reviewing = $state(false);
  let selected = $state<Dialogue>();
  const browsing = $derived(reviewing || !!selected);
  const tabs = $derived<{ value: Tab; label: string }[]>([
    { value: "text", label: t("字幕") },
    ...(enabled ? [{ value: "streams" as const, label: t("文本来源") }] : []),
    ...(service ? [{ value: "vocabulary" as const, label: t("词表") }] : []),
    { value: "style", label: t("外观") },
  ]);
  function pickTab(next: Tab) {
    dismiss();
    queuedSelection = undefined;
    // A translated selection is transient. Unlike a history entry it has
    // nowhere to receive a result after leaving this view.
    if (selected && !reviewing && pending === selected) request();
    if (next !== "streams") draft = undefined;
    tab = next;
    reviewing = false;
    selected = undefined;
  }
  $effect(() => {
    if (trial && panel) trial = undefined;
    if ((!panel && !trial) || !tabs.some(t => t.value === tab)) untrack(() => pickTab("text"));
  });

  function tryReading() {
    if (!finishEditing()) return;
    if (needsConfirmation) draft = previewSources;
    trial = new Map(Array.from(reader.lines, ([source, line]) => [source, line.text]));
    onresume();
  }

  $effect(() => {
    if (!trial || !playing) return;
    const samples = reader.selected.length && !reader.selected.includes("") ? reader.selected
      : reader.candidates.size ? reader.candidates : reader.lines.keys();
    for (const source of samples) {
      const line = reader.lines.get(source);
      if (!line || trial.get(source) === line.text) continue;
      const timer = setTimeout(onopen, 200);
      return () => clearTimeout(timer);
    }
  });

  function selectSources(names?: string[]) {
    if (needsConfirmation && names) draft = names.filter(Boolean);
    else {
      draft = undefined;
      reader.select(names ?? []);
    }
  }
  function configure() {
    if (!finishEditing()) return;
    dismiss();
    configuring = true;
    if (!panel) onopen();
  }
  export function finishEditing() {
    if (configuring) {
      configuring = false;
      return false;
    }
    if (quick && !quick.value.trim()) {
      quick = undefined;
      return true;
    }
    if (quick) return saveQuick();
    if (!glossary || glossary.save()) return true;
    pickTab("vocabulary");
    return false;
  }
  function resume() {
    if (!finishEditing()) return;
    if (choosing && needsConfirmation && current && previewSources.length) reader.select(previewSources);
    onresume();
  }
  function openBar() {
    onopen();
    if (needsConfirmation) pickTab("streams");
  }

  function setAutomatic(value: boolean) {
    if (value && blocked) return configure();
    const autoService = !value ? undefined : interrupted?.always ? service?.activationId : reader.options.autoService;
    automatic = value;
    interrupted = undefined;
    reader.save({ autoService });
    if (value && reader.needsConfirmation && reader.candidates.size) {
      if (!panel) onopen();
      pickTab("streams");
    }
  }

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
    if (service) pickTab(tab);
    if (!service) {
      automatic = enabled && !!next.model && !!next.activationId && reader.options.autoService === next.activationId;
    } else if (service.activationId !== next.activationId) {
      forgetContext();
      if (automatic || interrupted) {
        // Permission for later sessions stays with the address it was given for.
        const moved = service.protocol !== next.protocol || service.baseUrl !== next.baseUrl;
        interrupted = { always: !moved && (interrupted?.always ?? always) };
      }
      automatic = false;
      blocked = "";
    }
    if (reader.options.autoService && reader.options.autoService !== next.activationId) reader.save({ autoService: undefined });
    if (live && service) live.translation = "";
    error = "";
    service = next;
  }
  function configured(next: TranslationConfig, start: boolean) {
    applyConfig(next);
    configuring = false;
    blocked = "";
    if (start) {
      if (!enabled) {
        enabled = true;
        reader.save({ enabled });
      }
      setAutomatic(true);
    }
  }
  async function switchProfile(id: string) {
    if (!finishEditing()) return;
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

  // Display fragments immediately. Even a cached translation can be a
  // typewriter prefix, so coalesce extensions until the line has settled.
  const history = $state<Dialogue[]>([]);
  let live = $state<Dialogue & Reading>();
  let pending = $state<Dialogue>();
  let queuedSelection = $state<Dialogue>();
  let failed = $state<Dialogue>();
  let partial = $state("");
  let problem = $state("");
  let stream = $state.raw<ReturnType<typeof translationStream>>();
  const current = $derived.by((): Dialogue | undefined => {
    if (tab !== "streams") return selected ?? live;
    const preview = needsConfirmation ? reader.read(previewSources) : reader.reading;
    if (preview?.source === live?.source && preview?.text === live?.text) return live;
    return preview && { text: preview.text, source: preview.source, translation: "" };
  });
  // Pin only the display. Reading, history and the active stream continue normally.
  const display = $derived(current && {
    entry: current,
    text: current.text, source: current.source,
    translation: current === pending && (panel || partial) ? partial : current.translation,
    language: current === pending ? target?.lang : current.language,
    waiting: current === pending || current === queuedSelection || !!current.finishing,
    problem: current === failed ? problem : "",
  });
  let pinned = $state.raw<typeof display>();
  const visible = $derived(pinned ?? display);
  let choice = $state.raw<{ text: string; original: boolean; below: boolean }>();
  let fromButton = $state(false);
  let menuInstalled = $state(inTauri);
  let menuShown = $state(false);
  const originalSelected = $derived(!!choice?.original);
  const singleEntry = $derived(!choice || !/[\n=＝]/.test(choice.text));
  const canTranslate = $derived(enabled && tab !== "streams" && !switching);
  const menuItems = $derived.by(() => {
    if (!originalSelected || !service?.model) return [];
    return [
      ...(canTranslate ? [{ action: "translate", title: t("用 Hitode 翻译") }] : []),
      ...(singleEntry ? [
        { action: "terms", title: t("加入术语表") },
        { action: "names", title: t("加入人名表") },
      ] : []),
    ];
  });
  // WebKit installs a responder once. Android confirms each floating menu.
  const integrated = $derived(!fromButton && (menuInstalled || menuShown));
  function menuAction(action: string) {
    if (action === "shown") {
      menuShown = originalSelected;
    } else if (choice?.original && menuItems.some(item => item.action === action)) {
      if (action === "translate") translateSelection(choice.text);
      if (action === "terms" || action === "names") void addEntry(choice.text, action);
    }
  }
  const enqueueMenu = commandQueue();
  let published = false;
  function publishMenu(items: typeof menuItems) {
    if (!published && !items.length) return;
    published = !!items.length;
    void enqueueMenu(() => call<boolean | null>("set_subtitle_menu", { items }, null))
      .then(ready => menuInstalled = !!ready, () => menuInstalled = false);
  }
  $effect(() => {
    if (inTauri) publishMenu(fromButton ? [] : menuItems);
  });

  function unpin() {
    if (choice) window.getSelection()?.removeAllRanges();
    choice = pinned = undefined;
    menuShown = fromButton = false;
  }
  function dismiss() {
    closeLookup();
    unpin();
  }

  // The word looked up in the pinned line, from a tap on its original text.
  const canLookUp = $derived(prefs.subtitleStyle.lookup && dictionaries.items.length > 0);
  type Place = { top?: string; bottom?: string; height: string };
  let word = $state.raw<{ element: HTMLElement; text: string; offset: number; result: Lookup | undefined; place: Place }>();
  const nextWord = $derived(word && wordStart(word.text, word.offset + Math.max(1, word.result?.words[0]?.length ?? 0)));
  let lookups = 0;
  function closeLookup() {
    lookups++;
    word = undefined;
  }
  async function lookUpAt(element: HTMLElement, line: typeof display, offset: number) {
    if (!line) return;
    const id = ++lookups;
    const result = await lookUp(line.text.slice(offset)).catch(() => undefined);
    if (id !== lookups) return;
    pinned = line;
    // The popup takes the larger side of the bar. If that is too low to read
    // in, it starts from the edge of the screen and covers part of the bar.
    const box = (element.closest(".caption") ?? element).getBoundingClientRect();
    const below = innerHeight - box.bottom > box.top;
    const space = Math.max(box.top, innerHeight - box.bottom) - 8;
    const low = space < 240;
    const height = `${Math.max(space, 240)}px`;
    word = {
      element, text: line.text, offset, result,
      place: below ? { height, ...(low ? { bottom: "max(8px, var(--safe-bottom))" } : { top: `${box.bottom + 8}px` }) }
        : { height, ...(low ? { top: "max(8px, var(--safe-top))" } : { bottom: `${innerHeight - box.top + 8}px` }) },
    };
  }
  function addWord(found: Word) {
    const entry = pinned?.entry;
    return addCard(card(found, word!.text, word!.offset, {
      translation: entry?.translation ?? "", source: game?.title ?? "", current: entry === live,
    }), prefs.ankiDeck);
  }
  const onadd = $derived(prefs.ankiCards && ankiSupported() ? addWord : undefined);
  function lookUpNext() {
    if (word && nextWord !== undefined) void lookUpAt(word.element, pinned, nextWord);
  }
  $effect(() => {
    if (untrack(() => dictionaries.items.length)) return;
    void loadDictionaries().catch(() => {});
  });
  const mark = $derived.by(() => {
    const length = word?.result?.words[0]?.length;
    return word && length ? { start: word.offset, length } : undefined;
  });
  /** Close the open lookup, if there is one. */
  export function dismissLookup() {
    if (!word) return false;
    dismiss();
    return true;
  }

  function selectable(node: HTMLElement) {
    let pressing: number | undefined;
    let pressed: { element: HTMLElement; line: typeof display; offset: number | undefined } | undefined;
    function press(event: PointerEvent) {
      pressed = undefined;
      if (!event.isPrimary || event.button !== 0 || !(event.target as Element).closest("[data-subtitle]")) return;
      pressing = event.pointerId;
      fromButton = false;
      pinned ??= display;
      const element = (event.target as Element).closest<HTMLElement>('[data-subtitle="original"]');
      // A tap that clears a selection looks nothing up.
      if (canLookUp && element && !choice) {
        pressed = { element, line: pinned, offset: characterAt(element, event.clientX, event.clientY) };
      }
    }
    function tap() {
      if (pressed?.offset !== undefined && !choice) void lookUpAt(pressed.element, pressed.line, pressed.offset);
      pressed = undefined;
    }
    function refresh() {
      const selection = window.getSelection();
      const text = selection && !selection.isCollapsed && node.contains(selection.anchorNode)
        ? selection.toString().trim() : "";
      if (selection && text) {
        const range = selection.getRangeAt(0);
        closeLookup();
        pinned ??= display;
        choice = {
          text,
          original: !!node.querySelector('[data-subtitle="original"]')?.contains(range.commonAncestorContainer),
          below: !panel && range.getBoundingClientRect().top < innerHeight / 2,
        };
      } else {
        choice = undefined;
        if (pressing === undefined && !word) unpin();
      }
    }
    function release(event: PointerEvent) {
      if (pressing !== event.pointerId) return;
      pressing = undefined;
      refresh();
    }
    node.addEventListener("pointerdown", press);
    node.addEventListener("click", tap);
    document.addEventListener("selectionchange", refresh);
    window.addEventListener("pointerup", release, true);
    window.addEventListener("pointercancel", release, true);
    return () => {
      publishMenu([]);
      node.removeEventListener("pointerdown", press);
      node.removeEventListener("click", tap);
      document.removeEventListener("selectionchange", refresh);
      window.removeEventListener("pointerup", release, true);
      window.removeEventListener("pointercancel", release, true);
      dismiss();
    };
  }

  $effect.pre(() => {
    // While choosing, show the combined preview without buying translations
    // or putting each intermediate source choice in the dialogue history.
    if (tab === "streams" && enabled) return;
    const next = reader.reading;
    untrack(() => {
      if (live && next && live.text === next.text && live.source === next.source) return;
      if (live && endsDialogue(live, next, performance.now())) remember(history, live);
      live = next && { ...next, translation: "" };
    });
  });

  $effect(() => {
    if (!enabled && !panel) return;
    let connected = true;
    const changed = subscribeHost<TranslationConfig>("translation-config-changed", applyConfig);
    void changed.ready.then(async () => {
      if (!connected) return;
      const config = await translationConfig();
      if (connected) applyConfig(config);
    }).catch(reason => { if (connected) error = translationError(reason); });
    return () => {
      connected = false;
      changed.close();
    };
  });

  $effect(() => onHostEvent<SubtitleAction>("subtitle-shortcut", action => {
    if (playing) shortcut(action);
    else if (panel && tab === "text" && !configuring && !quick) panelShortcut(action);
  }));

  $effect(() => {
    if (!enabled) return;
    const stopReader = untrack(() => reader.connect(reason => { error = reason; enabled = false; }));
    const stopMenu = onHostEvent<string>("subtitle-menu", menuAction);
    const client = translationStream(({ text: value, error: reason, done, usage: totals, retryAfter, omittedEffort }) => {
      if (totals) usage = totals;
      if (omittedEffort) notice = t("服务不支持思考强度，已改为跟随服务。");
      if (!pending) return;
      if (!done) {
        partial = value;
        return;
      }
      if (reason === "auth" || reason === "payment") {
        blocked = translationError(reason);
        if (automatic) interrupted = { always };
        automatic = false;
        request();
        return;
      }
      if (reason) {
        failed = pending;
        problem = translationError(reason);
        if (retryAfter && automatic && pending === live && !retried) {
          const item = pending;
          retryTimer = setTimeout(() => request(item, false, true), retryAfter * 1000);
        }
      } else {
        pending.translation = value;
        pending.language = target?.lang ?? "";
        pending.target = target?.id;
      }
      pending = undefined;
      partial = "";
      if (queuedSelection) request(queuedSelection, true);
    });
    stream = client;
    return () => {
      clearTimeout(retryTimer);
      stopMenu();
      pickTab("text");
      stopReader();
      client.close();
      stream = undefined;
      trial = undefined;
      hidden = automatic = false;
      interrupted = undefined;
    };
  });

  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let retried = false;
  function request(item?: Dialogue, manual = false, retry = false, finish?: Parameters<NonNullable<typeof stream>["submit"]>[2]) {
    clearTimeout(retryTimer);
    retried = retry;
    if (item && blocked) return configure();
    if (!item || item === queuedSelection) queuedSelection = undefined;
    partial = problem = "";
    failed = undefined;
    // Without subtitles nothing would answer.
    pending = stream && item;
    if (!item || !service || !instructions) {
      stream?.submit(undefined, "normal", finish);
      return;
    }
    const mode = item !== live
      ? { history: surroundings(history, item, instructions.target, service.contextTurns) }
      : (manual || retry) && item.translation ? "retry" : "normal";
    stream?.submit({
      text: item.text, readyAt: manual ? 0 : live?.readyAt ?? 0, revision: service.revision, instructions,
    }, mode, finish);
  }

  function translateLive() {
    // A lookup or a selection can hold an older line on the bar. Show the new
    // one before paying for its translation.
    const held = pinned && pinned.entry !== live;
    dismiss();
    if (live && !held && pending !== live) request(live, true);
  }

  // The service may charge for a request it already has. Let one for a line
  // that moved into the history finish there.
  function finishInHistory(entry: Dialogue | undefined) {
    if (!entry || !history.includes(entry)) return;
    const language = target?.lang ?? "";
    const id = target?.id;
    entry.finishing = true;
    return ({ text, error, usage: totals }: { text: string; error: string | null; usage?: Usage }) => {
      entry.finishing = false;
      if (totals) usage = totals;
      if (error) return;
      entry.translation = text;
      entry.language = language;
      entry.target = id;
    };
  }

  let previousInstructions: typeof instructions;
  // Subscribe to input identity only. An incoming token or editing a draft
  // must never be treated as a new request.
  $effect.pre(() => {
    const item = live;
    const open = enabled && !configuring && !choosing && !reader.skipping &&
      stream && service?.model && instructions && !hidden;
    const active = open && automatic && !needsConfirmation;
    const context = instructions;
    untrack(() => {
      if (active && item && pending === item && context === previousInstructions) return;
      if (active && item && context !== previousInstructions) item.translation = "";
      previousInstructions = context;
      request(active && !item?.translation ? item : undefined, false, false, open ? finishInHistory(pending) : undefined);
    });
  });
  /** Keep the past translations on display, but out of later requests. */
  function forgetContext() {
    for (const entry of history) entry.target = undefined;
    if (live) live.target = undefined;
  }
  async function clearContext() {
    if (!service) return;
    forgetContext();
    request();
    try {
      await clearTranslationContext(service.revision);
      notice = t("已清空翻译上下文");
    } catch (reason) {
      error = translationError(reason);
    }
  }

  function review() {
    if (browsing) {
      pickTab("text");
      return;
    }
    dismiss();
    reviewing = true;
    selected = history[0];
  }

  export function shortcut(action: SubtitleAction) {
    if (trial) return onopen();
    if (action === "subtitle-history") {
      onopen();
      reviewing = true;
      selected = history[0];
    } else if (action === "subtitle-hide" && enabled) {
      hidden = !hidden;
    } else if (action === "subtitle-translate" && live && service?.model) {
      hidden = false;
      // Showing the bar restarts automatic translation or cancels a request.
      void tick().then(translateLive);
    } else onopen();
  }

  /** The same shortcuts press the buttons of the open panel. */
  function panelShortcut(action: SubtitleAction) {
    if (action === "subtitle-history") {
      if (live || selected || history.length) review();
    } else if (action === "subtitle-hide") {
      if (enabled && !browsing) hidden = !hidden;
    } else if (current && service?.model && enabled && !choice && !pending && !current.finishing && !switching) request(current, true);
  }

  let readingSection = $state<HTMLElement>();
  function readEntry(entry: Dialogue) {
    dismiss();
    selected = entry;
    if (matchMedia("(max-width: 520px)").matches) {
      void tick().then(() => readingSection?.scrollIntoView({ block: "start" }));
    }
  }

  const historyIndex = $derived(reviewing && selected ? history.indexOf(selected) : -1);
  function browse(delta: number) {
    const entry = history[historyIndex - delta];
    if (entry) readEntry(entry);
    else if (delta > 0 && historyIndex === 0) pickTab("text");
  }

  $effect(() => {
    if (!panel || !reviewing || quick) return;
    const stop = spatialNav.onTab(delta => { browse(delta); return true; });
    function arrow(event: KeyboardEvent) {
      if (choice || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      browse(event.key === "ArrowLeft" ? -1 : 1);
    }
    window.addEventListener("keydown", arrow);
    return () => {
      stop();
      window.removeEventListener("keydown", arrow);
    };
  });

  let original = $state<HTMLElement>();
  let translated = $state<HTMLElement>();
  let notice = $state("");
  function toggleSelection() {
    if (choice) dismiss();
    else if (original) {
      fromButton = true;
      window.getSelection()?.selectAllChildren(original);
    }
  }
  async function copyText(element: HTMLElement | undefined, both = false) {
    if (!element) return;
    try {
      await navigator.clipboard.writeText(both && translated ? element.innerText + "\n" + translated.innerText : choice?.text ?? element.innerText);
      notice = t("已复制");
    } catch {
      if (!choice && both && translated) {
        window.getSelection()?.setBaseAndExtent(element, 0, translated, translated.childNodes.length);
      } else if (!choice) window.getSelection()?.selectAllChildren(element);
      notice = t("无法写入剪贴板，请手动复制");
    }
  }
  function translateSelection(word: string) {
    // The displayed line can be older than the live one.
    const line = visible?.entry;
    if (!panel) onopen();
    pickTab("text");
    selected = { text: word, source: t("选中文字"), translation: "", within: line?.within ?? line };
    // The native menu may stay open across a new automatic request. Keep
    // its action usable without discarding the in-flight dialogue.
    if (pending) queuedSelection = selected;
    else request(selected, true);
  }
  let quick = $state<{ word: string; kind: "names" | "terms"; value: string; entry: Dialogue | undefined }>();
  let quickInput = $state<HTMLInputElement>();
  let quickError = $state("");

  function saveQuick() {
    if (!quick || !vocabulary) return false;
    const { word, kind, value } = quick;
    if (!value.trim()) {
      quickInput?.focus();
      return false;
    }
    try {
      const rows = vocabulary[kind].trimEnd();
      saveVocabulary(dateEdits(vocabulary, {
        ...vocabulary, [kind]: (rows ? rows + "\n" : "") + word + " = " + value.trim(),
      }));
      quick = undefined;
      return true;
    } catch {
      quickError = t("无法保存词表。");
      return false;
    }
  }

  async function completeQuick(translate: boolean) {
    const entry = quick?.entry;
    if (!saveQuick()) return;
    if (!translate || !entry) return;
    pickTab("text");
    if (entry !== live) {
      reviewing = history.includes(entry);
      selected = entry;
    } else onresume();
    await tick();
    if (pending !== entry && current === entry) request(entry, true);
  }

  async function addEntry(word: string, kind: "names" | "terms") {
    if (!panel) onopen();
    if (touch && vocabulary && !glossary?.hasChanges() && !choosing &&
      !vocabulary[kind].split("\n").some(row => entryKey(row) === entryKey(word))) {
      quickError = "";
      quick = { word, kind, value: "", entry: enabled && current?.text === visible?.text ? current : undefined };
      dismiss();
      await tick();
      quickInput?.focus();
      return;
    }
    pickTab("vocabulary");
    await tick();
    await glossary?.addEntry(word, kind);
  }
  $effect(() => {
    if (!notice) return;
    const timer = setTimeout(() => (notice = ""), 2200);
    return () => clearTimeout(timer);
  });
</script>

{#snippet shortcutKey(action: SubtitleAction)}
  {#if device.platform === "macos"}<kbd>{MAC_SHORTCUTS[action]}</kbd>{/if}
{/snippet}

{#snippet selectionActions()}
  {#each menuItems as item}
    <button class="quiet" onclick={() => menuAction(item.action)}>{item.title}</button>
  {/each}
{/snippet}

{#if panel && configuring}
  <div class="panel" role="dialog" aria-modal="true" aria-label={t("翻译提供方")}>
    <header>
      <button class="quiet" onclick={() => configuring = false}><Icon name="chevron-left" />{t("返回")}</button>
      <h2>{t("字幕与翻译")}</h2>
    </header>
    <div class="inner scroll">
      <TranslationService onconfigured={configured} blocked={!!blocked} resuming={automatic || !!interrupted} />
    </div>
  </div>
{:else if panel && quick}
  <form class="panel quick" aria-label={quick.kind === "names" ? t("加入人名表") : t("加入术语表")}
    onsubmit={event => { event.preventDefault(); void completeQuick(!!quick?.entry); }}>
    <div class="row">
      <span class="word">{quick.word}</span> =
      <label class="field input-wrap"><input bind:this={quickInput} aria-label={t("译文")} placeholder={t("译文")} bind:value={quick.value} /></label>
    </div>
    <div class="actions">
      <button type="button" class="quiet" onclick={() => quick = undefined}>{t("取消")}</button>
      {#if quick.entry}
        <button type="button" class="quiet" disabled={!quick.value.trim()} onclick={() => completeQuick(false)}>{t("保存")}</button>
      {/if}
      <button class="primary" disabled={!quick.value.trim()}>{quick.entry ? t("保存并重译本句") : t("保存")}</button>
    </div>
    {#if quickError}<p class="error" role="alert">{quickError}</p>{/if}
  </form>
{:else if panel}
  <div class="panel" role="dialog" aria-modal="true" aria-label={t("字幕与翻译")}>
    <header>
      {#if onback}
        <button class="quiet back" aria-label={t("返回")} onclick={onback}><Icon name="chevron-left" /><span>{t("返回")}</span></button>
      {/if}
      <h2>{t("字幕与翻译")}</h2>
      <div data-pad-tabs>
        <SettingsSeg label={t("字幕与翻译")} value={tab} onpick={pickTab} options={tabs} />
      </div>
      <button class="primary" data-pad-default onclick={resume} disabled={choosing && needsConfirmation && (!previewSources.length || !current)}>
        {choosing && needsConfirmation ? t("确认并继续") : glossary?.hasChanges() ? t("保存并继续") : t("继续")}
      </button>
    </header>
    {#if tab === "style"}
      <div class="inner scroll"><SubtitleAppearance {reader} {target} profile={service} /></div>
    {:else if tab !== "vocabulary"}
      <div class="body">
        <section class="reading scroll" bind:this={readingSection} {@attach selectable}>
          <div class="heading">
            <Icon name="captions" />{choosing ? t("预览") : t("原文")}
            <span>{visible?.source ?? ""}</span>
            {#if tab === "text" && (live || selected || history.length)}
              <button class="quiet" onclick={review} aria-pressed={browsing}>
                <Icon name="clock" />{browsing ? t("返回当前") : t("回看")}{@render shortcutKey("subtitle-history")}
              </button>
            {/if}
          </div>
          {#if visible}
            {#if reviewing}
              <div class="actions">
                <button class="quiet" disabled={historyIndex >= history.length - 1} onclick={() => browse(-1)}><Icon name="chevron-left"/>{t("上一句")}</button>
                <button class="quiet" onclick={() => browse(1)}>{t("下一句")}<Icon name="chevron-right"/></button>
              </div>
            {/if}
            <p class="original" data-subtitle="original" lang={originalLang(visible.text)} bind:this={original}><MarkedText text={visible.text} {mark} /></p>
            {#if visible.translation}
              <p class="original translated" data-subtitle="translation" lang={visible.language} bind:this={translated}>{visible.translation}</p>
            {:else if visible.waiting}
              <p class="hint">{t("翻译中…")}</p>
            {/if}
            {#if visible.problem}<p class="error" role="alert">{visible.problem}</p>{/if}
            <div class="actions" role="group" onpointerdown={e => choice && e.preventDefault()}>
              {#if choice}
                {#if !integrated || device.platform === "macos"}{@render selectionActions()}{/if}
              {:else if service?.model && enabled && tab !== "streams"}
                <button class="secondary" disabled={!!pending || !!current?.finishing || switching} onclick={() => request(current, true)}>
                  {visible.translation || visible.problem ? t("重新翻译") : t("翻译本句")}{@render shortcutKey("subtitle-translate")}
                </button>
              {/if}
              <button class="quiet" onclick={toggleSelection}>{choice ? t("取消选择") : t("选中原文")}</button>
              {#if canLookUp && !choice}
                <button class="quiet" onclick={() => original && void lookUpAt(original, visible, wordStart(visible.text, 0) ?? 0)}>{t("查词")}</button>
              {/if}
              <button class="quiet" onclick={() => copyText(original)}>{t("复制")}</button>
              {#if !choice && visible.translation && !visible.waiting}
                <button class="quiet" onclick={() => copyText(translated)}>{t("复制译文")}</button>
                <button class="quiet" onclick={() => copyText(original, true)}>{t("复制双语")}</button>
              {/if}
            </div>
            {#if notice}<p class="hint" role="status">{notice}</p>{/if}
          {:else}
            <p class="empty">{enabled ? t("点「继续」并推进一句对白，即可查看原文。") : t("开启字幕后，继续游戏即可查看原文。")}</p>
          {/if}
        </section>
        <section class="controls scroll">
          {#if word}
            <WordLookup result={word.result} onnext={nextWord === undefined ? undefined : lookUpNext} onclose={dismiss} {onadd} />
          {:else if tab === "streams"}
            <SubtitleSources {reader} ontrial={tryReading} selected={previewSources} onselect={selectSources} {needsConfirmation} />
          {:else if reviewing}
            <div class="heading">{t("本局回看")}<span>{history.length}</span></div>
            {#if !history.length}<p class="empty">{t("暂无历史对话。")}</p>{/if}
            {#each history as entry (entry)}
              <button class="quiet entry" aria-pressed={entry === selected} onclick={() => readEntry(entry)}>
                <span lang={originalLang(entry.text)}>{entry.text}</span>
                {#if entry.translation}<span lang={entry.language}>{entry.translation}</span>
                {:else if entry.finishing}<span>{t("翻译中…")}</span>{/if}
              </button>
            {/each}
          {:else}
            <div class="row">
              {t("字幕")}
              <SettingsSwitch {touch} label={t("字幕")} checked={enabled} onchange={value => {
                if (!value && !finishEditing()) return;
                error = "";
                enabled = value;
                reader.save({ enabled: value, ...(!value ? { autoService: undefined } : {}) });
              }} />
            </div>
            {#if enabled && service?.model}
              {#if blocked}
                <button class="quiet confirm" onclick={configure}>{blocked} · {t("去修改")}<Icon name="chevron-right" size={16} /></button>
              {/if}
              <div class="row">
                {t("自动翻译")}
                <SettingsSwitch {touch} label={t("自动翻译")} checked={automatic || (!!blocked && !!interrupted)} onchange={setAutomatic} />
              </div>
              {#if automatic}
                <div class="row">
                  {t("本游戏始终自动翻译")}
                  <SettingsSwitch {touch} label={t("本游戏始终自动翻译")} checked={always}
                    onchange={value => reader.save({ autoService: value ? service?.activationId : undefined })} />
                </div>
                <p class="hint">{t("开启后，下次启动会向当前提供方发送对白，可能产生费用。")}</p>
              {/if}
              {#if needsConfirmation || reader.hasAlternatives}
                <button class="quiet confirm" onclick={() => pickTab("streams")}>
                  {t("确认文本来源")}<Icon name="chevron-right" size={16} />
                </button>
              {/if}
              <div class="row">
                {t("仅显示译文")}
                <SettingsSwitch {touch} label={t("仅显示译文")} checked={prefs.subtitleStyle.translationOnly}
                  onchange={value => { prefs.subtitleStyle.translationOnly = value; savePrefs(); }} />
              </div>
              {#if service.profiles.length > 1}
                <TranslationProfileSelect config={service} disabled={switching} onpick={switchProfile} />
              {/if}
              {#if !blocked}
                <button class="quiet confirm" onclick={configure}>{t("翻译提供方")}<Icon name="chevron-right" size={16} /></button>
              {/if}
              <p class="hint">{t("本局请求 {0} 次 · 已报告 {1} Token", usage.requests, usage.reported ? usage.tokens : "—")}
                {#if usage.reported < usage.requests} · {t("部分用量未返回")}{/if}
              </p>
              <p class="hint">{service.model} · {target?.label}<br />{service.contextTurns
                ? t("翻译时，当前原文、近期对话和词表会发送至 {0}。", service.baseUrl)
                : t("翻译时，当前原文和词表会发送至 {0}。", service.baseUrl)}</p>
            {:else}
              <button class="quiet confirm" onclick={configure}>
                {service?.model ? t("翻译提供方") : t("配置翻译服务")}<Icon name="chevron-right" size={16} />
              </button>
            {/if}
            {#if enabled && dictionaries.items.length}
              <div class="row">
                {t("点击原文查词")}
                <SettingsSwitch {touch} label={t("点击原文查词")} checked={prefs.subtitleStyle.lookup}
                  onchange={value => { prefs.subtitleStyle.lookup = value; savePrefs(); }} />
              </div>
            {/if}
            {#if enabled}
              <div class="actions">
                <button class="quiet" onclick={() => hidden = !hidden}>
                  <Icon name={hidden ? "eye" : "eye-off"} />{hidden ? t("显示字幕") : t("隐藏字幕")}{@render shortcutKey("subtitle-hide")}
                </button>
                {#if service?.model}
                  <button class="quiet" onclick={clearContext}>{t("清空上下文")}</button>
                {/if}
              </div>
            {/if}
            {#if automatic}<p class="hint">{t("隐藏字幕时暂停自动翻译，仍可回看原文。")}</p>{/if}
            {#if error || reader.error}<p class="error" role="alert">{error || reader.error}</p>{/if}
          {/if}
        </section>
      </div>
    {/if}
    <!-- Keep drafts while browsing sources or selecting a word. -->
    {#if target && vocabulary}
      <div class="inner scroll" hidden={tab !== "vocabulary"}>
        {#key target.id}
          <SubtitleGlossary bind:this={glossary} {target} {game} local={vocabulary} onsave={saveVocabulary} />
        {/key}
      </div>
    {/if}
  </div>
{:else if enabled && playing && trial}
  <button class="trial primary" onclick={onopen} {@attach region}>{t("返回文本来源")}</button>
{:else if enabled && playing && !hidden}
  <!-- Under the bar, so the next tap on its text looks up another word. -->
  {#if word}<div class="backdrop" role="presentation" onclick={dismiss} {@attach modal}></div>{/if}
  <SubtitleBar lookup={canLookUp} {mark} profile={service?.profileId || "1"} waiting={!!visible?.waiting}
    text={visible?.text ?? ""} {frame} {inset} {compact} {needsConfirmation} {selectable} selecting={!!choice}
    {reader} onopen={openBar} onfix={blocked ? configure : undefined}
    ontranslate={service?.model && live && !choice && !needsConfirmation
      ? translateLive : undefined}
    translator={!!service?.model} {automatic} onauto={() => setAutomatic(!automatic)}
    translation={visible?.translation ?? ""} problem={blocked || visible?.problem || ""} {target} />
  {#if word}
    <div class="lookup" role="dialog" aria-label={t("查词")} style:top={word.place.top} style:bottom={word.place.bottom} style:--space={word.place.height}>
      <WordLookup result={word.result} onnext={nextWord === undefined ? undefined : lookUpNext} onclose={dismiss} {onadd} />
    </div>
  {/if}
  {#if choice && !integrated && (menuItems.length || !inTauri)}
    <div class="selection" class:below={choice.below} role="group" onpointerdown={e => e.preventDefault()} {@attach region}>
      {@render selectionActions()}
      <button class="quiet" aria-label={t("取消选择")} onclick={dismiss}><Icon name="close" size={17} /></button>
    </div>
  {/if}
{/if}

<svelte:window onresize={() => { if (word) dismiss(); }} />

<style>
  .backdrop { position: absolute; inset: 0; pointer-events: auto; }
  .lookup {
    position: absolute;
    pointer-events: auto;
    inset-inline: var(--safe-left) var(--safe-right);
    margin-inline: auto;
    width: min(520px, calc(100% - 24px - var(--safe-left) - var(--safe-right)));
    max-height: min(440px, calc(var(--space) - max(8px, var(--safe-top), var(--safe-bottom))));
    display: flex;
    flex-direction: column;
    box-sizing: border-box;
    padding: 4px 8px 12px 16px;
    border: 1px solid var(--line);
    border-radius: 16px;
    color: var(--fg);
    background: var(--panel);
    box-shadow: 0 12px 40px rgb(0 0 0 / 40%);
  }
  .panel.quick { height: max-content; width: min(510px, 90%); padding: 12px 16px; gap: 8px; overflow: auto; }
  .quick .word { max-width: 40%; overflow-wrap: anywhere; max-height: 3em; overflow: auto; }
  .quick .field { flex: 1; min-width: 0; }
  .quick .actions { justify-content: flex-end; }
  .quick .actions button:first-child { margin-right: auto; }
  .trial { position: absolute; top: max(12px, var(--safe-top)); pointer-events: auto; }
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
    box-sizing: border-box;
    border: 1px solid var(--line);
    background: var(--panel);
    color: var(--fg);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.4);
    overflow: hidden;
    font-size: 14px;
  }
  @media (prefers-reduced-motion: no-preference) {
    .panel { animation: appear 120ms ease-out; }
    @keyframes appear { from { opacity: 0; transform: translateY(4px); } }
  }
  :global(:root[data-input="pad"]) .panel {
    bottom: calc(var(--safe-bottom) + 52px);
    max-height: calc(100% - max(12px, var(--safe-top)) - var(--safe-bottom) - 52px);
  }
  header, .row, .heading, .actions, .quiet { display: flex; align-items: center; gap: 6px; }
  header { container-type: inline-size; flex: none; padding: 10px 16px; border-bottom: 1px solid var(--line); }
  header .primary { flex: none; white-space: nowrap; }
  h2 { flex: 1; overflow: hidden; text-overflow: ellipsis; font-size: 16px; font-weight: 600; white-space: nowrap; }
  h2, p { margin: 0; }
  .quiet { color: var(--accent); padding: 0 6px; font-size: 13px; min-height: 40px; box-sizing: border-box; }
  .confirm { width: 100%; justify-content: space-between; padding: 0; }
  .back { gap: 2px; padding-left: 0; }
  [data-pad-tabs] { margin-left: auto; min-width: 0; overflow-x: auto; scrollbar-width: none; }
  [data-pad-tabs] :global(button) { min-height: 40px; }
  [data-pad-tabs] :global(.seg) { max-width: none; flex-wrap: nowrap; }
  .inner { padding: 12px 18px; overflow: auto; container-type: inline-size; }
  .body { display: grid; grid-template-columns: 1.08fr 1fr; min-height: 0; }
  .reading, .controls { min-width: 0; padding: 16px; overflow-y: auto; }
  .reading { background: var(--field); display: flex; flex-direction: column; gap: 12px; }
  .reading > * { flex-shrink: 0; }
  .heading { font-weight: 600; min-height: 34px; white-space: nowrap; }
  .heading span, .hint, .error { font-size: 12px; color: var(--fg3); font-weight: 400; }
  .heading span { flex: 1; overflow: hidden; text-overflow: ellipsis; }
  kbd { font: inherit; font-size: 11px; font-weight: 400; color: var(--fg3); }
  .empty { color: var(--fg2); line-height: 1.6; margin: auto 0; }
  .original { white-space: pre-wrap; text-wrap: balance; font-size: clamp(16px, 2.5vmin, 21px);
    line-height: 1.55; overflow-wrap: anywhere; user-select: text; -webkit-user-select: text; }
  .translated { color: var(--accent); }
  .hint, .error { margin: 6px 0; line-height: 1.45; overflow-wrap: anywhere; }
  .error { color: var(--danger); }
  .reading .actions { margin-top: auto; }
  .actions { flex-wrap: wrap; gap: 2px; }
  .actions button { white-space: nowrap; }
  .selection {
    position: absolute;
    pointer-events: auto;
    /* Isolate the temporary strip from Android WebView's selection repaint. */
    transform: translateZ(0);
    inset-inline: var(--safe-left) var(--safe-right);
    top: max(12px, var(--safe-top));
    margin: auto;
    width: fit-content;
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    padding-inline: 4px;
    border-radius: 16px;
    background: rgb(20 26 38 / 94%);
    box-shadow: inset 0 0 0 1px #ffffff26, 0 3px 14px #0003;
  }
  .selection.below { top: auto; bottom: max(var(--safe-bottom), min(24%, 120px)); }
  .selection .quiet { justify-content: center; min-width: 44px; min-height: 44px; color: white; padding: 0 10px; }
  .selection .quiet:first-child:not(:only-child) { color: #badcff; font-weight: 550; }
  .selection .quiet:hover, .selection .quiet:active { background: #ffffff20; border-radius: 12px; }
  .row { justify-content: space-between; min-height: 44px; container-type: inline-size; }
  .row :global(.sw)::before { content: ""; position: absolute; width: 100cqw; right: 0; top: -9px; bottom: -9px; }
  .secondary { background: var(--panel); font-size: 13px; padding-inline: 12px; margin-right: 3px; }
  .entry { display: grid; width: 100%; text-align: left; padding: 10px; border-radius: 10px; color: var(--fg); overflow-wrap: anywhere; }
  .entry span + span { color: var(--fg2); }
  .entry[aria-pressed="true"] { background: color-mix(in srgb, var(--accent) 12%, transparent); color: var(--accent); }
  :global([data-menu="cards"]) .panel {
    border: 0;
    border-radius: 30px;
    background: var(--bg);
    box-shadow: var(--shadow), 0 20px 52px #0003;
  }
  :global([data-menu="cards"]) header { padding: 14px 18px; border: 0; }
  :global([data-menu="cards"]) .back {
    background: var(--panel);
    box-shadow: var(--shadow);
    border-radius: 50%;
    width: 42px;
    justify-content: center;
    padding: 0;
    color: var(--fg);
    flex: none;
  }
  :global([data-menu="cards"]) .back span { display: none; }
  :global([data-menu="cards"]) .primary:not(:disabled) { box-shadow: var(--button-shadow); }
  :global([data-menu="cards"]) .body { padding: 0 14px 14px; gap: 12px; }
  :global([data-menu="cards"]) :is(.reading, .controls, .inner) {
    border-radius: 20px;
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  :global([data-menu="cards"]) .inner { margin: 0 14px 14px; }
  :global([data-menu="cards"]) .secondary { color: var(--accent); background: var(--control-fill); }
  .actions button:disabled { color: var(--fg3); cursor: default; }
  :global([data-menu="cards"]) .heading { color: var(--accent); }
  @media (max-height: 540px) {
    :global([data-menu="cards"]) .panel { border-radius: 24px; }
    :global([data-menu="cards"]) header { padding: 6px 12px; }
    :global([data-menu="cards"]) .body { padding: 0 8px 8px; gap: 8px; }
    :global([data-menu="cards"]) .inner { margin: 0 8px 8px; }
    .panel { height: 340px; font-size: 13px; }
    .body, .inner { flex: 1; }
    header { padding: 4px 12px; }
    .reading, .controls { padding: 8px 14px; gap: 6px; }
  }
  @container (max-width: 610px) { h2 { display: none; } }
  @media (max-width: 520px) {
    .body { grid-template-columns: 1fr; overflow-y: auto; }
    .reading, .controls { overflow: visible; }
    header { flex-wrap: wrap; justify-content: space-between; }
    [data-pad-tabs] { order: 1; margin: 0 auto; max-width: 100%; }
  }
</style>
