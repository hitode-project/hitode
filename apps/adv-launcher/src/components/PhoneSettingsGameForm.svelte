<script lang="ts">
  import ArchTag, { exeOption } from "./ArchTag.svelte";
  import FontOptions from "./FontOptions.svelte";
  import GameFontFiles from "./GameFontFiles.svelte";
  import GameFontMap from "./GameFontMap.svelte";
  import GameSubtitles from "./GameSubtitles.svelte";
  import GameLaunchOptions from "./GameLaunchOptions.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { revealC, revealGame } from "../lib/reveal";
  import { t } from "../lib/i18n.svelte";
  import { untrack } from "svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import PhoneSettingsHeader from "./PhoneSettingsHeader.svelte";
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
  import Cover from "./Cover.svelte";
  import GamePlaces from "./GamePlaces.svelte";
  import { appearance, displayEffects } from "../lib/prefs.svelte";
  import { nav } from "../lib/nav.svelte";
  import { GameForm } from "../lib/settings-form.svelte";
  import type { Codepage } from "../lib/host";
  import type { Game } from "../lib/types";
  import { textLang } from "../lib/text-lang";

  let { game }: { game: Game } = $props();


  // The parent re-creates this form when the game changes.
  const form = new GameForm(untrack(() => game));
  const setup = $derived(form.setup);
  const fonts = GameForm.FONTS;
  const floating = $derived(appearance.cardPanels);
</script>

{#snippet head(key: OverrideKey, label: string, lang?: string)}
  <span class="t">
    <i class="dot" aria-hidden="true"></i><span {lang}>{label}</span>{#if form.overridden(key)}<span class="sr">{t("（已单独设置）")}</span>{/if}
  </span>
  <button class="quiet rst" aria-label={t("{0} 恢复为全局设置", label)} onclick={() => form.reset(key)}>{t("恢复")}</button>
{/snippet}

{#snippet chevron()}
  <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 6l4 4 4-4"></path></svg>
{/snippet}

<div class="screen">
  <PhoneSettingsHeader title={t("此游戏的设置")} />

  <main class="scroll settings-groups" aria-label={t("此游戏的设置")}>
    <div>
      {#if !floating}<h1>{t("此游戏的设置")}</h1>{/if}
      <div class="game">
        <Cover {game} style="width: {floating ? 52 : 20}px; flex: none; border-radius: {floating ? 12 : 3}px" />
        <span lang={textLang(game.title)} class="ellipsis">{game.title}</span>
      </div>
    </div>

    {#if form.error}<p class="err" role="alert">{form.error}</p>{/if}
    {#if device.gameView || device.simulated}
      <p class="note">{t("光盘与字体设置在下次启动时生效。")}</p>
    {/if}

    <section class="sec" aria-labelledby="pg-run">
      <h2 id="pg-run">{t("运行")}</h2>
      <div class="row">
        <span class="t">{t("主程序")}</span>
        <label class="selw mono-sel">
          <span class="sel-label">{form.exe}</span>
          <ArchTag arch={form.archOf(form.exe)} />
          {@render chevron()}
          <select aria-label={t("主程序")} onchange={(e) => form.setExe(e.currentTarget.value)}>
            {#each form.exes as exe (exe)}
              <option value={exe} selected={exe === form.exe}>{exeOption(exe, form.archOf(exe))}</option>
            {/each}
          </select>
        </label>
      </div>
      {#if !game.setup}<GameLaunchOptions {form} />{/if}
      {#if !device.windowsNative}
        <div class="row">
          <span class="t" style="display: flex; flex-direction: column; gap: 3px">
            <span>{t("编码")}</span>
            <span class="enc ellipsis" lang={game.codepage === 950 ? "zh-TW" : game.codepage === 936 ? "zh-CN" : "ja"}>{form.encPreview}</span>
          </span>
          <label class="selw">
            <span class="sel-label">{game.codepage === 936 ? t("简体中文") : game.codepage === 950 ? t("繁体中文") : t("日文")}</span>
            {@render chevron()}
            <select aria-label={t("编码")} value={String(game.codepage)} onchange={(e) => form.setCodepage(Number(e.currentTarget.value) as Codepage)}>
              <option value="932">{t("日文")}</option>
              <option value="936">{t("简体中文")}</option>
              <option value="950">{t("繁体中文")}</option>
            </select>
          </label>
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
      {#if device.gameView || device.simulated}
        <div class="row">
          <span class="t">{t("光盘")}</span>
          <span class="val" style="font-size: 12px">{t("更换光盘需重新启动游戏")}</span>
        </div>
        {#each setup.discs as disc, i (`${i}:${disc}`)}
          <div class="row sm">
            <span class="drv">{GameForm.LETTERS[i] ?? `#${i + 1}`}</span>
            <span class="disc ellipsis">{disc}</span>
            <button class="quiet" style="margin-right: var(--outdent)" aria-label={t("移除 {0}", disc)} onclick={() => form.removeDisc(i)}>{t("移除")}</button>
          </div>
        {/each}
        <div class="row sm">
          <button class="quiet" style="margin-left: var(--outdent)" onclick={() => form.addDisc()} disabled={form.discsFull}>{t("添加光盘镜像…")}</button>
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
      {#if device.gameView || device.simulated}
        <div class="row">
          <span class="t">{t("高级设置")}</span>
          {#if form.advancedCount}<span class="val" style="font-size: 12px">{t("已单独设置 {0} 项", form.advancedCount)}</span>{/if}
          <button class="quiet" style="margin-right: var(--outdent)" onclick={() => nav.go({ name: "game-advanced", gameId: game.id })}>
            {t("打开…")}
          </button>
        </div>
      {/if}
      {#if floating}<GamePlaces {game} />{/if}
    </section>

    {#if !game.setup}<GameSubtitles {form} />{/if}

    {#if device.embedded}
      <section class="sec" aria-labelledby="pg-view">
        <h2 id="pg-view">{t("画面")}</h2>
        {#if device.gameView || device.simulated}
          <div class="row" class:ov={form.overridden("scale") || form.overridden("customAspect") || form.overridden("customZoom")}>
            {@render head("scale", t("缩放"))}
            <SettingsSeg
              variant="phone-sheet"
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
                <span class="val mono">{formatAspect(form.value("customAspect"))}</span>
              </div>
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

    {#if device.gameView || device.simulated}
      <section class="sec" aria-labelledby="pg-font">
        <h2 id="pg-font">{t("字体")}</h2>
        <GameFontFiles {form} />
        {#each fonts as f (f.key)}
          {@const cur = form.value(f.key)}
          <div class="row" class:ov={form.overridden(f.key)}>
            {@render head(f.key, f.name, f.lang)}
            <label class="selw">
              <span class="sel-label">{cur === "auto" ? t("自动") : cur.startsWith("font:") ? cur.slice(5) : cur}</span>
              {@render chevron()}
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
              <div>
                <span lang={f.lang} style="font-size: 12px; color: var(--fg3)">{f.name}</span>
                <span class="pvl" lang={f.lang} style:font-family={GameForm.fontFamily(form.value(f.key), f.lang)}>{f.preview}</span>
              </div>
            {/each}
          </div>
        </div>
        <div class="row" class:ov={form.overridden("smooth")}>
          {@render head("smooth", t("字形平滑"))}
          <SettingsSeg
            variant="phone-sheet"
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

      <section class="sec" aria-labelledby="pg-input">
        <h2 id="pg-input">{t("输入")}</h2>
        <div class="row" class:ov={form.overridden("ff")}>
          {@render head("ff", t("快进键"))}
          <SettingsSeg
            variant="phone-sheet"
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
    {/if}

    {#if !floating}
      <nav aria-label={t("更多")} class="more">
        {#if device.gameView || device.simulated}
          <button class="link" onclick={revealC}>
            <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2" y="2.8" width="12" height="3.4" rx="1"></rect><path d="M3 6.2v6.3A1.5 1.5 0 0 0 4.5 14h7a1.5 1.5 0 0 0 1.5-1.5V6.2M6.5 9h3"></path></svg>
            <span>{t("打开 C 盘")}</span>
          </button>
        {/if}
        <button class="link" disabled={game.offline !== null || permissionBlocked(game)} onclick={() => revealGame(game)}>
          <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" aria-hidden="true"><path d="M2 4.5A1.5 1.5 0 0 1 3.5 3h3l1.5 1.5h4.5A1.5 1.5 0 0 1 14 6v5.5a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 11.5z"></path></svg>
          <span>{t("打开所在文件夹")}</span>
        </button>
      </nav>
    {/if}

    {#if device.gameView || device.simulated}
      <div style="display: flex; justify-content: center; margin-top: -8px">
        <button class="quiet" disabled={!form.anyOverridden} onclick={() => form.resetAll()}>{t("全部恢复默认")}</button>
      </div>
    {/if}
  </main>
</div>


<style>
  .screen {
    --mark: var(--accent);
    --font-serif-ja: "Hiragino Mincho ProN", "Yu Mincho", "Noto Serif CJK JP", "Noto Serif JP", serif;
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  main {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 12px) calc(var(--safe-left) + 20px);
    display: flex;
    flex-direction: column;
    gap: 30px;
    scrollbar-width: none;
  }
  main::-webkit-scrollbar {
    display: none;
  }
  h1 {
    margin: 0;
    font-size: 30px;
    line-height: 1.25;
    font-weight: 600;
  }
  .game {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-top: 8px;
    font-size: 15px;
    color: var(--fg2);
  }
  :global([data-panels="cards"]) main { gap: 18px; }
  :global([data-panels="cards"]) .game { font-size: 18px; font-weight: 600; color: var(--fg); gap: 18px; }
  .ellipsis {
    min-width: 0;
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
    box-sizing: border-box;
    flex-wrap: wrap;
    padding-block: calc(var(--inline-gap) / 2);
    align-items: center;
    gap: 10px;
    min-height: var(--row-height);
    border-bottom: 1px solid var(--line);
    font-size: var(--row-size);
  }
  .row > .quiet:last-child:not(:first-child) { margin-left: auto; }
  :global(.settings-disclosure) .row {
    flex-wrap: nowrap;
    gap: 6px;
  }
  :global(.settings-disclosure) .t {
    flex-shrink: 0;
    max-width: 38%;
  }
  :global(.settings-disclosure) .row.ov {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 4px 8px;
  }
  :global(.settings-disclosure) .row.ov .t {
    grid-column: 1 / -1;
    max-width: none;
  }
  :global(.settings-disclosure) .row.ov .rst {
    grid-area: 2 / 2;
  }
  .row.sm {
    min-height: var(--row-height-sm);
  }
  .t {
    position: relative;
    flex: 1 1 auto;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .dot {
    position: absolute;
    left: -12px;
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
    display: none;
  }
  .val {
    font-size: 14px;
    color: var(--fg3);
    overflow-wrap: anywhere;
  }
  .enc {
    font-family: var(--font-mono);
    font-size: 13px;
    color: var(--fg2);
  }
  .drv {
    flex: 0 0 auto;
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 22px;
    padding: 0 7px;
    border-radius: 6px;
    background: var(--field);
    color: var(--fg2);
  }
  .disc {
    flex: 1;
    font-family: var(--font-mono);
    font-size: 13px;
  }

  .note {
    margin: 0;
    font-size: 13px;
    line-height: 1.5;
    color: var(--fg3);
  }
  .err {
    margin: 0;
    padding: 9px 12px;
    border-radius: 10px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
    font-size: 13px;
    line-height: 1.45;
  }
  .selw {
    position: relative;
    flex: 0 0 auto;
    min-width: 136px;
    max-width: 180px;
    height: 40px;
    padding: 0 11px 0 12px;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    border-radius: 10px;
    background: var(--field);
    color: var(--fg);
    font-size: 14px;
    cursor: pointer;
  }
  .selw.mono-sel {
    flex-shrink: 1;
    max-width: 232px;
    font-family: var(--font-mono);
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
  .selw svg {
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
    gap: 14px;
    padding: 16px;
    border-radius: 14px;
    background: var(--field);
  }
  .pvl {
    display: block;
    margin-top: 2px;
    font-size: 19px;
    line-height: 1.5;
    color: var(--fg);
    overflow-wrap: anywhere;
  }
  .pv.sm-on .pvl {
    -webkit-font-smoothing: antialiased;
    -moz-osx-font-smoothing: grayscale;
  }
  .pv.sm-off .pvl {
    -webkit-font-smoothing: none;
    -moz-osx-font-smoothing: auto;
  }

  .more {
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--line);
  }
  .link {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 12px;
    width: 100%;
    min-height: 56px;
    font-size: 15px;
    color: var(--fg);
    cursor: pointer;
    border-bottom: 1px solid var(--line);
  }
  .link:active {
    background: var(--field);
  }
  .link:focus-visible {
    outline: 2px solid var(--mark);
    outline-offset: -2px;
    border-radius: 8px;
  }
  .link .ic {
    flex: 0 0 auto;
    color: var(--fg2);
  }

  /* The board's quiet button: a pill with a dimmed disabled state. */
  .quiet {
    box-sizing: border-box;
    min-height: var(--action-height);
    padding: 0 var(--action-padding);
    display: flex;
    align-items: center;
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: nowrap;
  }
  .quiet:active {
    background: var(--field);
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

  .custom-frame {
    padding: 12px 0 14px;
    border-bottom: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .cf-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 14px;
  }
  .cf-label {
    color: var(--fg2);
  }
  .cf-presets {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
  }
  .cf-pill {
    height: 34px;
    padding: 0 12px;
    border-radius: 17px;
    background: var(--field);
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
