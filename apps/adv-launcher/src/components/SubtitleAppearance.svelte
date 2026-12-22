<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { defaultSubtitleStyle, prefs, subtitleBackground, translationColor, type SubtitleStyle } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import type { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { TranslationConfig, TranslationTarget } from "../lib/translation";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let { target, profile, reader }: { reader?: SubtitleReader; target: TranslationTarget | undefined; profile: TranslationConfig | undefined } = $props();
  const style = $derived(prefs.subtitleStyle);
  const position = $derived(reader?.options.position ?? style.position);
  const by = $derived(style.colorBy);
  const lockLabel = $derived(style.locked ? t("解锁字幕框") : t("锁定字幕框"));
  const directions = [[-1, 0, "字幕左移"], [0, -1, "字幕上移"], [0, 1, "字幕下移"], [1, 0, "字幕右移"]] as const;
  // Controller confirmation cycles swatches without opening a native color dialog.
  const fills = [defaultSubtitleStyle.background, "#222842", "#183435", "#4c2436", "#000000"];
  const inks = [defaultSubtitleStyle.original, ...Object.values(defaultSubtitleStyle.language), ...Object.values(defaultSubtitleStyle.source)];
  const language = $derived(target?.color ?? "zh");
  const source = $derived(profile?.profileId || "1");
  const color = $derived(translationColor(language, source));
  const sample = $derived(language === "zh" ? "雨已经停了。我们一起走到车站吧？"
    : language === "en" ? "The rain has stopped. Shall we walk to the station together?"
    : language === "ja" ? "雨がやんだ。駅まで一緒に歩こうか？" : t("译文"));

  function change(patch: Partial<SubtitleStyle>) {
    setPref("subtitleStyle", { ...style, ...patch });
  }

  function move(dx: number, dy: number) {
    const { x, y } = position ?? { x: 0.5, y: 0 };
    const next = { x: Math.min(1, Math.max(0, x + dx / 10)), y: Math.min(1, Math.max(0, y + dy / 10)) };
    if (reader) reader.save({ position: next });
    else change({ position: next });
  }
</script>

{#snippet slider(key: "scale" | "width" | "lines" | "transparency", label: string, min: number, max: number)}
  <label class="slider">
    {label}
    <input type="range" aria-label={label} data-pad-default={key === "scale" ? "" : undefined} {min} {max} value={style[key]}
      oninput={(event) => change({ [key]: event.currentTarget.valueAsNumber })} />
    <span>{style[key]}{key === "lines" ? "" : "%"}</span>
  </label>
{/snippet}

{#snippet swatch(label: string, color: string, update: (color: string) => void, palette = inks)}
  <label class="swatch">
    <input type="color" value={color} aria-label={label} oninput={(event) => update(event.currentTarget.value)}
      onclick={(event) => {
        if (!spatialNav.active) return;
        event.preventDefault();
        update(palette[(palette.indexOf(color) + 1) % palette.length]!);
      }} />
    {label}
  </label>
{/snippet}

<div class="appearance">
  <div class="layout">
    <div class="sample">
      <div class="heading">
        {t("样式预览")}
        {@render swatch(t("底色"), style.background, (background) => change({ background }), fills)}
        <button class="quiet" onclick={() => {
          reader?.save({ position: undefined });
          setPref("subtitleStyle", { ...structuredClone(defaultSubtitleStyle), ...(reader ? { position: style.position } : {}) });
        }}>{t("重置")}</button>
      </div>
      <div class="preview" style:--x={position?.x ?? 0.5} style:--y={position?.y ?? 0}>
        <div class="lines" class:left={style.align === "left"} style:text-align={style.align} style:--lines={style.lines} style:width="{style.width}%" style:font-size="{style.scale}%" style:background={subtitleBackground()}>
          {#if !style.translationOnly}
            <div class="original" lang={language === "ja" ? "en" : "ja"} style:color={style.original}>
              {language === "ja" ? "The rain has stopped. Shall we walk to the station together?" : "雨がやんだ。駅まで一緒に歩こうか？"}
            </div>
          {/if}
          <div lang={target?.lang ?? "zh"} style:color>{sample}</div>
        </div>
      </div>
      <div class="position" role="group" aria-label={t("拖动字幕框")}>
        {#each directions as [dx, dy, label] (label)}
          <button class="icon-btn" aria-label={t(label)} title={t(label)} onclick={() => move(dx, dy)}>
            <span style:transform="rotate({Math.atan2(dy, dx)}rad)"><Icon name="chevron-right" /></span>
          </button>
        {/each}
        <button class="icon-btn" aria-label={lockLabel} title={lockLabel}
          aria-pressed={style.locked} onclick={() => change({ locked: !style.locked })}>
          <Icon name={style.locked ? "lock" : "unlock"} />
        </button>
      </div>
    </div>
    <div class="controls">
      {@render slider("scale", t("字号"), 75, 175)}
      {@render slider("width", t("窗口宽度"), 45, 100)}
      {@render slider("lines", t("最大行数"), 1, 6)}
      {@render slider("transparency", t("背景透明度"), 0, 100)}
      {#if reader}
        <div class="mode">
          {t("本游戏位置")}
          <button class="quiet" disabled={!reader.options.position} onclick={() => reader?.save({ position: undefined })}>{t("跟随全局")}</button>
        </div>
      {/if}
      <div class="mode">
        {t("字幕对齐")}
        <SettingsSeg label={t("字幕对齐")} value={style.align ?? "center"} onpick={align => change({ align })}
          options={[{ value: "center", label: t("居中") }, { value: "left", label: t("左对齐") }]} />
      </div>
      <div class="mode">
        {t("锁定时允许选词")}
        <SettingsSwitch touch={device.touch || device.phone} label={t("锁定时允许选词")} checked={!!style.selectLocked}
          onchange={selectLocked => change({ selectLocked })} />
      </div>
      <div class="mode">
        {t("仅显示译文")}
        <SettingsSwitch touch={device.touch || device.phone} label={t("仅显示译文")} checked={!!style.translationOnly} onchange={translationOnly => change({ translationOnly })} />
      </div>
      <div class="mode">
        {t("译文颜色")}
        <SettingsSeg variant={device.phone ? "phone" : "page"} label={t("译文颜色")} value={by} onpick={(colorBy) => change({ colorBy })}
          options={[{ value: "language", label: t("按语言") }, { value: "source", label: t("按提供方") }]} />
      </div>
      <div class="colors">
        {@render swatch(t("原文"), style.original, (original) => change({ original }))}
        {@render swatch(by === "language" ? target?.label ?? t("译文") : profile?.profileName || profile?.model || t("译文"), color,
          (ink) => change({ [by]: { ...style[by], [by === "language" ? language : source]: ink } }))}
      </div>
    </div>
  </div>
</div>

<style>
  .appearance { container-type: inline-size; font-size: 13px; }
  .layout { display: grid; grid-template-columns: 1fr minmax(272px, 1fr); gap: 20px; }
  .sample { display: flex; flex-direction: column; min-width: 0; }
  .heading, .mode, .colors, .swatch {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
  }
  .heading { color: var(--fg2); margin-bottom: 5px; }
  .heading button { color: var(--accent); }
  .preview {
    position: relative;
    flex: 1;
    min-height: 102px;
    overflow: hidden;
    border-radius: 12px;
    background: linear-gradient(125deg, #527083, #9caab0 57%, #b2a29a);
    font-size: 13px;
  }
  .lines {
    position: absolute;
    left: calc(var(--x) * 100%);
    top: calc(var(--y) * 100%);
    transform: translate(calc(var(--x) * -100%), calc(var(--y) * -100%));
    padding: 7px;
    border-radius: 11px;
    box-shadow: inset 0 1px 0 rgb(255 255 255 / 16%), 0 2px 7px rgb(0 0 0 / 16%);
    text-shadow: 0 0 2px #000, 0 1px 3px rgb(0 0 0 / 80%);
    box-sizing: border-box;
    text-align: center;
    line-height: 1.3;
  }
  .position { display: flex; justify-content: space-between; margin-top: 4px; }
  .position span { display: flex; }
  .position [aria-pressed="true"] { color: var(--accent); background: var(--sel); }
  .lines.left div { text-wrap: wrap; }
  .lines div {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: var(--lines);
    line-clamp: var(--lines);
    text-wrap: balance;
    overflow-wrap: anywhere;
    overflow: hidden;
  }
  .lines .original { font-size: 0.9em; margin-bottom: 0.16em; }
  .lines div:last-child { font-weight: 600; }
  .slider {
    display: grid;
    grid-template-columns: 6em minmax(0, 1fr) 3em;
    gap: 8px;
    align-items: center;
    min-height: 36px;
  }
  .slider input { width: 100%; height: 32px; margin: 0; accent-color: var(--accent); cursor: pointer; }
  .slider span { text-align: right; color: var(--fg2); font-variant-numeric: tabular-nums; }
  .mode { padding: 7px 0; border-top: 1px solid var(--line); }
  .mode, .colors, .heading { flex-wrap: wrap; }
  :global([data-panels="cards"]) .preview { border-radius: 18px; }
  :global([data-panels="cards"]) .position [aria-pressed="true"] { background: var(--control-fill); }
  .swatch { cursor: pointer; min-height: 34px; overflow-wrap: anywhere; }
  .swatch input {
    flex: none;
    width: 24px;
    height: 24px;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: 50%;
    overflow: hidden;
    cursor: pointer;
  }
  .swatch input::-webkit-color-swatch-wrapper { padding: 0; }
  .swatch input::-webkit-color-swatch { border: none; }
  @container (width > 540px) {
    :global(:root:not([data-input="pad"])) .sample {
      align-self: start;
      position: sticky;
      top: 0;
    }
    :global(:root:not([data-input="pad"])) .preview { min-height: clamp(102px, 100dvh - 270px, 240px); }
  }
  @media (max-height: 350px) {
    .slider { min-height: 28px; }
    .slider input { height: 28px; }
    .mode { padding: 4px 0; }
  }
  @container (max-width: 540px) {
    .layout { grid-template-columns: 1fr; gap: 8px; }
    .slider { min-height: 42px; }
  }
  /* Left and right change the focused range. Stack the groups so the pad
     can reach every position button without having to cross a range. */
  :global(:root[data-input="pad"]) .layout { grid-template-columns: 1fr; gap: 8px; }
  :global(:root[data-input="pad"]) .colors { justify-content: flex-end; gap: 12px; padding-top: 12px; }
  @container (min-width: 480px) {
    :global(:root[data-input="pad"]) .sample {
      display: grid;
      grid-template-columns: 1fr 1fr;
      gap: 2px 18px;
    }
    :global(:root[data-input="pad"]) .preview { grid-area: 1 / 1 / 3 / 2; }
  }
</style>
