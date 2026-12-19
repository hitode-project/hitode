<script lang="ts">
  import { SvelteMap } from "svelte/reactivity";
  import { call, onHostEvent } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import SubtitleBar from "./SubtitleBar.svelte";
  import type { Area } from "../lib/screen.svelte";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import SubtitleAppearance from "./SubtitleAppearance.svelte";

  interface Props {
    panel: boolean;
    playing: boolean;
    compact: boolean;
    frame: Area | undefined;
    inset: number;
    onopen: () => void;
    onback: (() => void) | undefined;
    onresume: () => void;
  }
  let { panel, playing, compact, frame, inset, onopen, onback, onresume }: Props = $props();

  type Tab = "text" | "streams" | "style";
  let tab = $state<Tab>("text");
  $effect(() => {
    if (!panel || (tab === "streams" && !lines.size)) tab = "text";
  });

  let enabled = $state(false);
  let error = $state("");
  let code = $state("");
  let activeCode = $state("");
  let busy = $state(false);
  let selected = $state("");
  let latestGdi = $state("");
  let latestHook = $state("");
  let latestManual = $state("");
  const lines = new SvelteMap<string, string>();
  // A manual source wins once it has produced real text.
  const current = $derived(selected || latestManual || latestHook || latestGdi);
  const text = $derived(lines.get(current) ?? "");
  const tabs = $derived<{ value: Tab; label: string }[]>([
    { value: "text", label: t("字幕") },
    ...(lines.size ? [{ value: "streams" as const, label: t("文本来源") }] : []),
    { value: "style", label: t("外观") },
  ]);

  function resetSources() {
    lines.clear();
    selected = latestGdi = latestHook = latestManual = "";
    code = activeCode = "";
  }

  $effect(() => {
    if (!enabled) return;
    type Reading = { source: string; text: string; hook: boolean; manual: boolean };
    const stop = onHostEvent<Reading[]>("game-subtitle", (batch) => {
      for (const { source, text, hook, manual } of batch) {
        if (!source) {
          resetSources();
        } else if (!text) {
          lines.delete(source);
          if (selected === source) selected = "";
          if (latestManual === source) latestManual = "";
          if (latestHook === source) latestHook = "";
          if (latestGdi === source) latestGdi = "";
        } else {
          // Keep all sources selectable. File paths and drawing metadata
          // should not win automatically over Japanese text.
          lines.set(source, text);
          if (manual) latestManual = source;
          else if (/[\p{Script=Hiragana}\p{Script=Katakana}]/u.test(text) ||
                   (/\p{Script=Han}/u.test(text) && !/\p{Script=Latin}/u.test(text))) {
            if (!hook) latestGdi = source;
            else if (source !== latestHook) {
              // Glyph draws may omit spaces from a line measured in full.
              const line = lines.get(latestHook)?.replace(/\s/g, "");
              if (!line?.includes(text.replace(/\s/g, ""))) latestHook = source;
            }
          }
        }
      }
    });
    void call("game_set_subtitles", { enabled: true }, null).catch((reason) => {
      enabled = false;
      error = String(reason);
    });
    return () => {
      stop();
      resetSources();
      void call("game_set_subtitles", { enabled: false }, null).catch((reason) => error = String(reason));
    };
  });

  async function setHook(next: string) {
    busy = true;
    error = "";
    try {
      await call("game_set_text_hook", { code: next }, null);
      code = activeCode = next;
    } catch (reason) {
      error = String(reason);
    } finally {
      busy = false;
    }
  }

  let original = $state<HTMLElement>();
  let notice = $state("");
  function selectText() {
    if (original) window.getSelection()?.selectAllChildren(original);
  }
  async function copyText() {
    try {
      await navigator.clipboard.writeText(text);
      notice = t("已复制");
    } catch {
      selectText();
      notice = t("无法写入剪贴板，请手动复制");
    }
  }
  $effect(() => {
    if (!notice) return;
    const timer = setTimeout(() => (notice = ""), 2200);
    return () => clearTimeout(timer);
  });
</script>

{#if panel}
  <div class="panel" role="dialog" aria-modal="true" aria-labelledby="subtitle-title">
    <header>
      {#if onback}
        <button class="quiet back" onclick={onback}><Icon name="chevron-left" />{t("返回")}</button>
      {/if}
      <h2 id="subtitle-title">{t("字幕与翻译")}</h2>
      <div data-pad-tabs>
        <SettingsSeg label={t("字幕与翻译")} value={tab} onpick={(value) => (tab = value)} options={tabs} />
      </div>
      <button class="primary" data-pad-default onclick={onresume}>{t("继续")}</button>
    </header>
    {#if tab === "style"}
      <div class="appearance scroll">
        <SubtitleAppearance />
      </div>
    {:else}
      <div class="body scroll">
        <div class="reading">
          <div class="heading"><Icon name="captions" />{t("日语原文")}{#if current}<span>{current}</span>{/if}</div>
          {#if text}
            <p class="original" lang="ja" bind:this={original}>{text}</p>
            <div class="actions">
              <button class="secondary" onclick={selectText}>{t("选中原文")}</button>
              <button class="secondary" onclick={copyText}>{t("复制")}</button>
            </div>
            <p class="hint" role="status">{notice || t("可在支持的设备上通过选词菜单翻译。")}</p>
          {:else}
            <p class="empty">{enabled ? t("等待游戏文字…") : t("开启字幕后，继续游戏即可查看原文。")}</p>
          {/if}
        </div>
        {#if tab === "streams"}
          <div class="streams" role="group" aria-label={t("文本来源")}>
            <button aria-pressed={!selected} onclick={() => (selected = "")}>
              {t("自动选择")}
              {#if !selected}<Icon name="check" />{/if}
            </button>
            <div class="choices scroll">
              {#each lines as [name, line] (name)}
                <button aria-pressed={selected === name} onclick={() => (selected = name)}>
                  <span class="stream-name">{name}</span>
                  <span class="preview" lang="ja">{line}</span>
                  {#if selected === name}<Icon name="check" />{/if}
                </button>
              {/each}
            </div>
          </div>
        {:else}
          <fieldset disabled={busy}>
            <div class="row">
              {t("日语字幕")}
              <SettingsSwitch label={t("日语字幕")} checked={enabled} onchange={(value) => { error = ""; enabled = value; }} />
            </div>
            <form onsubmit={(e) => { e.preventDefault(); void setHook(code.trim()); }}>
              <label class="field input-wrap">
                <input aria-label="H-Code" placeholder={t("H-Code（可选）")} bind:value={code}
                  autocapitalize="none" autocomplete="off" spellcheck="false" disabled={!enabled} />
              </label>
              <div class="actions">
                {#if activeCode}
                  <button class="quiet" type="button" onclick={() => void setHook("")}>{t("清除")}</button>
                {/if}
                <button class="secondary" disabled={!code.trim() || code.trim() === activeCode}>{t("应用")}</button>
              </div>
            </form>
            {#if error}<p class="error" role="alert">{error}</p>{/if}
          </fieldset>
        {/if}
      </div>
    {/if}
  </div>
{:else if enabled && playing}
  <SubtitleBar {text} {frame} {inset} {compact} {onopen} />
{/if}

<style>
  .panel {
    position: absolute;
    top: max(12px, var(--safe-top));
    bottom: max(12px, var(--safe-bottom));
    margin-block: auto;
    width: min(740px, calc(100% - 32px - 2 * max(var(--safe-left), var(--safe-right))));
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
  header, .row, .heading, .actions, .back {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  header {
    padding: 14px 18px;
    border-bottom: 1px solid var(--line);
  }
  h2 { font-size: 16px; font-weight: 600; padding-right: 8px; }
  h2, p, fieldset { margin: 0; }
  .back { gap: 2px; color: var(--accent); padding-left: 0; }
  [data-pad-tabs] { margin-left: auto; }
  .appearance { padding: 12px 20px 18px; overflow-y: auto; }
  .body {
    display: grid;
    grid-template-columns: 1.25fr 1fr;
    overflow-y: auto;
  }
  .reading, fieldset {
    min-width: 0;
    padding: 22px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .reading { background: var(--field); }
  .heading { font-weight: 600; }
  .heading span, .hint, .error { font-size: 12px; color: var(--fg3); font-weight: 400; }
  .empty { color: var(--fg2); line-height: 1.6; margin: auto 0; }
  .original {
    white-space: pre-wrap;
    text-wrap: balance;
    font-size: clamp(16px, 2.5vmin, 21px);
    line-height: 1.6;
    overflow-wrap: anywhere;
    user-select: text;
    -webkit-user-select: text;
  }
  .hint { line-height: 1.45; }
  .reading .actions { margin-top: auto; }
  fieldset { border: 0; }
  .row { justify-content: space-between; }
  .streams {
    min-width: 0;
    display: flex;
    flex-direction: column;
    padding: 10px;
    gap: 4px;
  }
  .choices {
    overflow-y: auto;
    max-height: clamp(132px, 36vh, 320px);
  }
  .streams button {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    width: 100%;
    min-height: 44px;
    padding: 0 10px;
    border-radius: 10px;
    cursor: pointer;
  }
  .streams button:hover { background: var(--hover); }
  .streams button[aria-pressed="true"] {
    color: var(--accent);
    background: color-mix(in srgb, var(--accent) 12%, transparent);
  }
  .streams button:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  :global(:root[data-input="pad"]) .streams button:focus { outline-offset: -2px; }
  .stream-name, .streams :global(svg) { flex: none; }
  .streams .preview {
    flex: 1;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    color: var(--fg2);
  }
  form { border-top: 1px solid var(--line); padding-top: 14px; }
  form .actions { margin-top: 10px; justify-content: flex-end; }
  .secondary { font-size: 13px; padding: 0 14px; }
  .secondary:disabled { opacity: 0.5; }
  .error { color: var(--danger); overflow-wrap: anywhere; }
  @media (max-height: 540px) {
    .panel { font-size: 13px; }
    header { padding: 8px 14px; }
    .reading, fieldset { padding: 10px 14px; gap: 8px; }
    .primary, .secondary, .field.input-wrap { height: 34px; }
    form { padding-top: 8px; }
    form .actions { margin-top: 8px; }
    .appearance { padding: 4px 14px 8px; }
  }
  @media (max-width: 720px) {
    h2 { position: absolute; clip-path: inset(50%); }
  }
  @media (max-height: 350px) {
    header { padding-block: 4px; }
    .appearance { padding-block: 4px; }
    .streams { padding-block: 8px; }
  }
  @media (max-width: 520px) {
    .body { grid-template-columns: 1fr; }
  }
</style>
