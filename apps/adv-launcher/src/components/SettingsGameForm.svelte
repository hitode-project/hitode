<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import FontOptions from "./FontOptions.svelte";
  import GameFontFiles from "./GameFontFiles.svelte";
  import GameFontMap from "./GameFontMap.svelte";
  import GameSubtitles from "./GameSubtitles.svelte";
  import GameLaunchOptions from "./GameLaunchOptions.svelte";
  import GameSheetHeader from "./GameSheetHeader.svelte";
  import { t } from "../lib/i18n.svelte";
  import { untrack } from "svelte";
  import ArchTag, { exeOption } from "./ArchTag.svelte";
  import Icon from "./Icon.svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import SettingsDisclosure from "./SettingsDisclosure.svelte";
  import { pictureSummary } from "../lib/upscaling.svelte";
  import DisplaySelect from "./DisplaySelect.svelte";
  import UpscalingSelect from "./UpscalingSelect.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import {
    ASPECT_PRESETS,
    CUSTOM_ASPECT_MAX,
    CUSTOM_ASPECT_MIN,
    CUSTOM_ZOOM_MAX,
    CUSTOM_ZOOM_MIN,
    formatAspect,
    formatZoom,
  } from "../lib/custom-frame";
  import { type OverrideKey } from "../lib/fake-settings";
  import { appearance, displayEffects } from "../lib/prefs.svelte";
  import GamePlaces from "./GamePlaces.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { canRevealGame, revealC, revealGame, revealLabel } from "../lib/reveal";
  import { nav } from "../lib/nav.svelte";
  import { GameForm } from "../lib/settings-form.svelte";
  import type { Codepage } from "../lib/host";
  import type { Game } from "../lib/types";

  let { game }: { game: Game } = $props();


  // The parent re-creates this form when the game changes.
  const form = new GameForm(untrack(() => game));
  function closeSettings() {
    if (!nav.requestBack()) nav.back();
  }
  const setup = $derived(form.setup);
  const fonts = GameForm.FONTS;
</script>

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape" && !e.defaultPrevented && !e.isComposing) {
      e.preventDefault();
      closeSettings();
    }
  }}
/>

{#snippet head(key: OverrideKey, label: string, lang?: string)}
  <span class="t">
    <i class="dot" aria-hidden="true"></i><span {lang}>{label}</span>{#if form.overridden(key)}<span class="sr">{t("（已单独设置）")}</span>{/if}
  </span>
  <button class="quiet rst" aria-label={t("{0} 恢复为全局设置", label)} onclick={() => form.reset(key)}>{t("恢复")}</button>
{/snippet}

<main class="scroll" style="flex: 1 1 0; min-height: 0; overflow: auto">
  <div class="sheet game-sheet" role="region" aria-labelledby="gs-title" aria-describedby="gs-game">
    <GameSheetHeader {game} title={t("此游戏的设置")} prefix="gs" onclose={closeSettings} />

    <div class="body settings-groups section-grid">
      {#if form.error}<p class="err" role="alert">{form.error}</p>{/if}
      {#if device.gameView || preview}
        <p class="note">{t("光盘与字体设置在下次启动时生效。")}</p>
      {/if}
      <div class="section-stack">
        <section class="sec" aria-labelledby="gs-run">
          <h2 id="gs-run">{t("运行")}</h2>
          <div class="row">
            <span class="t">{t("主程序")}</span>
            <label class="selw exe">
              <span class="sel-label">{form.exe}</span>
              <ArchTag arch={form.archOf(form.exe)} />
              <Icon name="chevron-down" size={12} stroke={1.6} />
              <select aria-label={t("主程序")} onchange={(e) => form.setExe(e.currentTarget.value)}>
                {#each form.exes as exe (exe)}
                  <option value={exe} selected={exe === form.exe}>{exeOption(exe, form.archOf(exe))}</option>
                {/each}
              </select>
            </label>
          </div>
          {#if !game.setup}<GameLaunchOptions {form} />{/if}
          {#if form.toolState.canSetEncoding}
            <div class="row">
              <span class="t" style="display: flex; flex-direction: column; gap: 3px">
                <span>{t("编码")}</span>
                <span class="enc ellipsis" lang={game.codepage === 950 ? "zh-TW" : game.codepage === 936 ? "zh-CN" : "ja"}>{form.encPreview}</span>
              </span>
              <SettingsSeg
                variant="sheet"
                label={t("编码")}
                value={String(game.codepage)}
                onpick={(v) => form.setCodepage(Number(v) as Codepage)}
                options={[
                  { value: "932", label: t("日文") },
                  { value: "936", label: t("简体中文") },
                  { value: "950", label: t("繁体中文") },
                ]}
              />
            </div>
          {:else if form.toolState.settings}
            <div class="row">
              <span class="t">{t("编码")}</span>
              <button class="quiet" disabled={form.toolState.busy} onclick={() => form.toolState.chooseLocale()}>
                {t("配置 Locale Emulator…")}
              </button>
            </div>
          {/if}
          {#if device.windowsNative && !game.setup}
            <div class="row">
              <span class="t">{t("跨设备游玩")}</span>
              <button class="quiet" onclick={() => nav.go({ name: "save-sync" }, { shareGame: game.id })}>
                {t("发送到已配对设备")}
              </button>
            </div>
          {/if}
          {#if device.saveSets}
            <div class="row">
              <span class="t">{t("存档")}</span>
              <button class="quiet" style="margin-right: var(--outdent)" onclick={() => nav.go({ name: "game-saves", gameId: game.id })}>
                {t("管理存档")}
              </button>
            </div>
          {/if}
          {#if device.gameView || preview}
            <div class="row">
              <span class="t">{t("光盘")}</span>
              <span class="val" style="font-size: 12px">{t("更换光盘需重新启动游戏")}</span>
            </div>
            {#each setup.discs as disc, i (`${i}:${disc}`)}
              <div class="row sm">
                <span class="drv">{GameForm.LETTERS[i] ?? `#${i + 1}`}</span>
                <span class="disc ellipsis">{disc}</span>
                <button class="quiet" aria-label={t("移除 {0}", disc)} onclick={() => form.removeDisc(i)}>{t("移除")}</button>
              </div>
            {/each}
            <div class="row sm">
              <button class="quiet" style="margin-left: var(--outdent)" onclick={() => form.addDisc()} disabled={form.discsFull}>
                {t("添加光盘镜像…")}
              </button>
            </div>
          {/if}
          {#if device.canLaunch || preview}
            <div class="row">
              <span class="t">{t("运行其他文件")}</span>
              {#if form.otherRunHint}
                <span class="val ellipsis" style="font-size: 12px">{form.otherRunHint}</span>
              {/if}
              <button class="quiet" style="margin-right: var(--outdent)" onclick={() => nav.go({ name: "game-run", gameId: game.id })}>
                {t("打开…")}
              </button>
            </div>
          {/if}
          {#if device.gameView || preview}
            <div class="row">
              <span class="t">{t("高级设置")}</span>
              {#if form.advancedCount}<span class="val" style="font-size: 12px">{t("已单独设置 {0} 项", form.advancedCount)}</span>{/if}
              <button class="quiet" style="margin-right: var(--outdent)" onclick={() => nav.go({ name: "game-advanced", gameId: game.id })}>
                {t("打开…")}
              </button>
            </div>
          {/if}
          {#if appearance.cardPanels}<GamePlaces {game} />{/if}
        </section>

        {#if !game.setup}<GameSubtitles {form} />{/if}

        {#if device.embedded}
        <section class="sec" aria-labelledby="gs-view">
          <h2 id="gs-view">{t("画面")}</h2>
          {#if device.gameView || preview}
            <div class="row" class:ov={form.overridden("scale") || form.overridden("customAspect") || form.overridden("customZoom")}>
              {@render head("scale", t("缩放"))}
              <SettingsSeg
                variant="sheet"
                label={t("缩放")}
                value={form.value("scale")}
                onpick={(v) => form.pick("scale", v)}
                options={device.touch
                  ? [
                      { value: "fit", label: t("适应") },
                      { value: "int", label: t("整数倍") },
                      { value: "stretch", label: t("拉伸") },
                      { value: "custom", label: t("自定义") },
                    ]
                  : [
                      { value: "fit", label: t("适应") },
                      { value: "int", label: t("整数倍") },
                      { value: "stretch", label: t("拉伸") },
                    ]}
              />
            </div>
            {#if device.touch && form.value("scale") === "custom"}
              <div class="custom-frame">
                <div class="cf-row">
                  <span class="cf-label">{t("目标比例")}</span>
                  <div class="cf-presets">
                    {#each ASPECT_PRESETS as p (p.label)}
                      <button
                        type="button"
                        class="quiet cf-pill"
                        class:on={Math.abs(form.value("customAspect") - p.aspect) <= 12}
                        onclick={() => form.pick("customAspect", p.aspect)}
                      >{p.label}</button>
                    {/each}
                  </div>
                  <span class="val mono">{formatAspect(form.value("customAspect"))}</span>
                </div>
                <input
                  class="cf-range"
                  type="range"
                  min={CUSTOM_ASPECT_MIN}
                  max={CUSTOM_ASPECT_MAX}
                  step={10}
                  value={form.value("customAspect")}
                  aria-label={t("目标比例")}
                  oninput={(e) => form.pick("customAspect", Number(e.currentTarget.value))}
                />
                <div class="cf-row">
                  <span class="cf-label">{t("画面大小")}</span>
                  <span class="val mono">{formatZoom(form.value("customZoom"))}</span>
                </div>
                <input
                  class="cf-range"
                  type="range"
                  min={CUSTOM_ZOOM_MIN}
                  max={CUSTOM_ZOOM_MAX}
                  step={10}
                  value={form.value("customZoom")}
                  aria-label={t("画面大小")}
                  oninput={(e) => form.pick("customZoom", Number(e.currentTarget.value))}
                />
              </div>
            {/if}
          {/if}
          <SettingsDisclosure collapsible={device.gameView || preview} label={t("画面效果")} value={pictureSummary(form.value("filter"), setup.overrides)}>
            <div class="row" class:ov={form.overridden("filter")}>
              {@render head("filter", t("超分辨率"))}
              <UpscalingSelect value={form.overridden("filter") ? form.value("filter") : "inherit"}
                inherit={form.global.filter}
                onpick={(v) => v === "inherit" ? form.reset("filter") : form.pick("filter", v)} />
            </div>
            {#if device.gameView || preview}
              {#each displayEffects as { key, label, options } (key)}
                <div class="row" class:ov={form.overridden(key)}>
                  {@render head(key, t(label))}
                  <DisplaySelect label={t(label)} {options} value={setup.overrides[key] ?? "inherit"}
                    inherit={form.global[key]} onpick={(v) => v === "inherit" ? form.reset(key) : form.pick(key, v)} />
                </div>
              {/each}
            {/if}
          </SettingsDisclosure>
        </section>
        {/if}
      </div>

      {#if device.gameView || preview}
        <div class="section-stack">
          <section class="sec" aria-labelledby="gs-font">
            <h2 id="gs-font">{t("字体")}</h2>
            <GameFontFiles {form} />
            {#each fonts as f (f.key)}
              {@const cur = form.value(f.key)}
              <div class="row" class:ov={form.overridden(f.key)}>
                {@render head(f.key, f.name, f.lang)}
                <svg class="arrow" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 8h10M9.5 4.5L13 8l-3.5 3.5"></path></svg>
                <label class="selw">
                  <span class="sel-label">{cur === "auto" ? t("自动") : cur.startsWith("font:") ? cur.slice(5) : cur}</span>
                  <Icon name="chevron-down" size={12} stroke={1.6} />
                  <select aria-label={t("{0} 的替换字体", f.name)} onchange={(e) => form.pick(f.key, e.currentTarget.value)}>
                    <option value="auto" selected={cur === "auto"}>{t("自动")}</option>
                    <FontOptions {form} value={cur} />
                  </select>
                </label>
              </div>
            {/each}
            <GameFontMap {form} />
            <div style="padding: 14px 0; border-bottom: 1px solid var(--line)">
              <div class="pv {form.smoothClass}" role="group" aria-label={t("字体预览")}>
                {#each fonts as f (f.key)}
                  <div class="pvr">
                    <span lang={f.lang} style="font-size: 12px; color: var(--fg3); white-space: nowrap">{f.name}</span>
                    <span class="pvl" lang={f.lang} style:font-family={GameForm.fontFamily(form.value(f.key), f.lang)}>{f.preview}</span>
                  </div>
                {/each}
              </div>
            </div>
            <div class="row" class:ov={form.overridden("smooth")}>
              {@render head("smooth", t("字形平滑"))}
              <SettingsSeg
                variant="sheet"
                label={t("字形平滑")}
                value={form.value("smooth")}
                onpick={(v) => form.pick("smooth", v)}
                options={[
                  { value: "game", label: t("跟随游戏") },
                  { value: "on", label: t("开") },
                  { value: "off", label: t("关") },
                ]}
              />
            </div>
          </section>

          <section class="sec" aria-labelledby="gs-input">
            <h2 id="gs-input">{t("输入")}</h2>
            <div class="row" class:ov={form.overridden("ff")}>
              {@render head("ff", t("快进键"))}
              <SettingsSeg
                variant="sheet"
                label={t("快进键")}
                value={form.value("ff")}
                onpick={(v) => form.pick("ff", v)}
                options={[
                  { value: "hold", label: t("按住") },
                  { value: "toggle", label: t("切换") },
                ]}
              />
            </div>

          </section>
        </div>
      {/if}

      {#if !appearance.cardPanels}
        <nav aria-label={t("更多")} style="display: flex; gap: 4px; margin: -8px 0 0 var(--outdent)">
          {#if device.gameView || device.simulated}
            <button class="quiet" onclick={revealC}>
              <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2" y="2.8" width="12" height="3.4" rx="1"></rect><path d="M3 6.2v6.3A1.5 1.5 0 0 0 4.5 14h7a1.5 1.5 0 0 0 1.5-1.5V6.2M6.5 9h3"></path></svg>
              <span>{t("打开 C 盘")}</span>
            </button>
          {/if}
          <button class="quiet" title={displayWinPath(game.path)} disabled={game.offline !== null || permissionBlocked(game)} onclick={() => revealGame(game)}>
            <Icon name="folder" size={15} />
            <span>{t(canRevealGame() ? revealLabel() : "打开所在文件夹")}</span>
          </button>
        </nav>
      {/if}
    </div>

    <div class="foot">
      {#if device.gameView || preview}
        <button class="quiet" disabled={!form.anyOverridden} onclick={() => form.resetAll()}>{t("全部恢复默认")}</button>
      {/if}
      <div style="flex: 1"></div>
      <button class="primary" onclick={() => nav.back()}>{t("完成")}</button>
    </div>
  </div>
</main>


<style>
  .sheet {
    --pop: #ffffff;
    --mark: var(--accent);
    --font-serif-ja: "Hiragino Mincho ProN", "Yu Mincho", "Noto Serif CJK JP", "Noto Serif JP", serif;
    position: relative;
    width: 560px;
    max-width: calc(100% - 48px);
    margin: 40px auto;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    border-radius: 16px;
    background: var(--pop);
    box-shadow: 0 0 0 1px var(--line), 0 12px 40px rgba(0, 0, 0, 0.08);
  }
  :global(:root[data-theme="dark"][data-panels="plain"]) .sheet {
    --pop: #222224;
    box-shadow: 0 0 0 1px var(--line), 0 12px 40px rgba(0, 0, 0, 0.3);
  }
  .body {
    padding: 20px 24px;
    display: flex;
    flex-direction: column;
    gap: 24px;
  }
  .note {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.5;
    color: var(--fg3);
  }
  .err {
    margin: 0;
    padding: 8px 12px;
    border-radius: 9px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .foot .quiet { margin-left: var(--outdent); }
  .foot {
    position: sticky;
    bottom: 0;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 16px 24px 20px;
    border-top: 1px solid var(--line);
    border-radius: 0 0 16px 16px;
    background: var(--pop);
  }

  .ellipsis {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sec {
    display: flex;
    flex-direction: column;
  }
  .sec h2 {
    margin: 0 0 2px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: var(--row-height);
    border-bottom: 1px solid var(--line);
    font-size: var(--row-size);
  }
  .row.sm {
    min-height: var(--row-height-sm);
  }
  .t {
    position: relative;
    flex: 1 1 auto;
    min-width: 0;
  }
  .dot {
    position: absolute;
    left: -14px;
    top: calc(50% - 3px);
    width: 6px;
    height: 6px;
    border-radius: 3px;
    background: var(--mark);
    opacity: 0;
    transition: opacity var(--motion-fast) ease;
  }
  .row.ov .dot {
    opacity: 1;
  }
  .row:not(.ov) .rst {
    visibility: hidden;
  }
  .val {
    font-size: 13px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .enc {
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--fg2);
  }
  .drv {
    flex: 0 0 auto;
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 20px;
    padding: 0 6px;
    border-radius: 5px;
    background: var(--field);
    color: var(--fg2);
  }
  .disc {
    flex: 1;
    min-width: 0;
    font-family: var(--font-mono);
    font-size: 13px;
  }
  .arrow {
    flex: 0 0 auto;
    color: var(--fg3);
  }

  .selw {
    position: relative;
    flex: 0 1 auto;
    min-width: 156px;
    max-width: 240px;
    height: 32px;
    padding: 0 10px 0 12px;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font-size: 13px;
    cursor: pointer;
    transition: background-color var(--motion-fast) ease;
  }
  .selw.exe {
    font-family: var(--font-mono);
  }
  .selw:hover {
    background: var(--sel);
  }
  .selw:has(select:focus-visible) {
    outline: 2px solid var(--mark);
    outline-offset: 2px;
  }
  .sel-label {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .selw :global(svg) {
    flex: 0 0 auto;
    pointer-events: none;
    color: var(--fg3);
  }
  .selw select {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    opacity: 0;
    cursor: pointer;
  }

  .pv {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px 18px;
    border-radius: 12px;
    background: var(--field);
  }
  .pvr {
    display: grid;
    grid-template-columns: 96px minmax(0, 1fr);
    align-items: baseline;
    column-gap: 12px;
  }
  .pvl {
    font-size: 21px;
    line-height: 1.5;
    color: var(--fg);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .pv.sm-on .pvl {
    -webkit-font-smoothing: antialiased;
    -moz-osx-font-smoothing: grayscale;
  }
  .pv.sm-off .pvl {
    -webkit-font-smoothing: none;
    -moz-osx-font-smoothing: auto;
  }

  /* The board's quiet button: a pill with an icon gap and a dimmed disabled state. */
  .quiet {
    box-sizing: border-box;
    min-height: var(--action-height);
    padding: 0 var(--action-padding);
    display: flex;
    align-items: center;
    gap: 8px;
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: nowrap;
  }
  .quiet:focus-visible {
    outline-color: var(--mark);
    outline-offset: 2px;
  }
  .quiet[disabled] {
    cursor: default;
    color: var(--fg3);
    opacity: 0.6;
    background: transparent;
  }
  .primary {
    white-space: nowrap;
  }

  .custom-frame {
    padding: 12px 0 14px;
    border-bottom: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .cf-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    font-size: 13px;
  }
  .cf-label {
    color: var(--fg2);
  }
  .cf-presets {
    display: flex;
    gap: 4px;
    margin-left: auto;
  }
  .cf-pill {
    height: 26px;
    padding: 0 9px;
    border-radius: 13px;
    background: var(--field);
    font-size: 12px;
  }
  .cf-pill.on {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .cf-range {
    width: 100%;
    accent-color: var(--mark);
  }
  .mono {
    font-family: var(--font-mono);
  }
  @media (prefers-reduced-motion: reduce) {
    .dot {
      transition: none;
    }
  }
</style>
