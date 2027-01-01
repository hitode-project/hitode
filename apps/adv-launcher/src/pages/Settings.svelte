<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import WindowsTools from "../components/WindowsTools.svelte";
  import WindowsCompanion from "../components/WindowsCompanion.svelte";
  import { unfold } from "../lib/transitions";
  import { slide } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import AndroidStorageSetting from "../components/AndroidStorageSetting.svelte";
  import CopyImportsSetting from "../components/CopyImportsSetting.svelte";
  import GamepadSettingRow from "../components/GamepadSettingRow.svelte";
  import RadialSettingRow from "../components/RadialSettingRow.svelte";
  import GameStorageSetting from "../components/GameStorageSetting.svelte";
  import ScreenshotStorageSetting from "../components/ScreenshotStorageSetting.svelte";
  import SaveStorageSetting from "../components/SaveStorageSetting.svelte";
  import SaveSyncSetting from "../components/SaveSyncSetting.svelte";
  import WineEnvironmentSetting from "../components/WineEnvironmentSetting.svelte";
  import ClearCacheSetting from "../components/ClearCacheSetting.svelte";
  import StorageUsage from "../components/StorageUsage.svelte";
  import { preview } from "../lib/bridge";
  import SectionPage from "../components/SectionPage.svelte";
  import AppMark from "../components/AppMark.svelte";
  import Icon from "../components/Icon.svelte";
  import UpscalingSelect from "../components/UpscalingSelect.svelte";
  import SettingsDisclosure from "../components/SettingsDisclosure.svelte";
  import { pictureSummary } from "../lib/upscaling.svelte";
  import DisplaySelect from "../components/DisplaySelect.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import { DEFAULT_SOURCE_ORDER, SOURCE_PREF } from "../lib/metadata";
  import SourceSettings from "../components/SourceSettings.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import JitRow from "../components/JitRow.svelte";
  import { jit } from "../lib/jit.svelte";
  import { reportContents } from "../lib/fake-settings";
  import { nav } from "../lib/nav.svelte";
  import { prefs, appearance, displayEffects } from "../lib/prefs.svelte";
  import { general, retryTracking, setPref as set } from "../lib/settings-form.svelte";
  import { playtimeTracking } from "../lib/play-sync.svelte";
  import { motionMs } from "../lib/reduced-motion";
  import { updates } from "../lib/updates.svelte";

  // Let CSS balance the cards as asynchronous settings arrive. Once the user
  // interacts, pin the existing break so expanding a card cannot move a peer.
  function holdColumns(stack: HTMLElement) {
    function pin() {
      if (!appearance.cardPanels || stack.querySelector(".column-start")) return;
      const cards = Array.from(stack.children);
      const first = cards[0]?.getBoundingClientRect().left;
      cards.find(card => card.getBoundingClientRect().left !== first)?.classList.add("column-start");
    }
    stack.addEventListener("pointerdown", pin, true);
    stack.addEventListener("focusin", pin);
    return () => {
      stack.removeEventListener("pointerdown", pin, true);
      stack.removeEventListener("focusin", pin);
    };
  }

  let contentsOpen = $state(false);
  const phone = $derived(device.phone);
  const enabledSources = $derived(DEFAULT_SOURCE_ORDER.filter((source) => prefs[SOURCE_PREF[source]]).length);
  const touch = $derived(phone || device.touch);
  const updateAvailable = $derived(typeof updates.status === "object" && Boolean(updates.status.latest));
  const aboutMeta = $derived.by(() => {
    if (updates.installing) return t("正在下载更新…");
    if (typeof updates.status === "object" && updates.status.latest) return t("有新版本 {0}", updates.status.latest);
    return `${t("版本")} ${device.version}`;
  });
</script>

{#snippet aboutEntry()}
  <section class="sec" aria-labelledby="g-about">
    <h2 id="g-about">{t("关于")}</h2>
    <button class="look about-entry" aria-label={t("关于")} onclick={() => nav.go({ name: "about" })}>
      <AppMark size={38} />
      <span class="about-copy">
        <span class="about-name">Hitode</span>
        <span class="meta" class:has-update={updateAvailable}>{aboutMeta}</span>
      </span>
      {#if updateAvailable}<span class="update-dot" aria-hidden="true"></span>{/if}
      <Icon name="chevron-right" />
    </button>
  </section>
{/snippet}

{#snippet subtitles()}
  <button class="look" onclick={() => nav.go({ name: "subtitles" })}>
    <span class="t">{device.windowsNative ? t("词典与词表") : t("字幕与翻译")}</span><Icon name="chevron-right" />
  </button>
{/snippet}

{#snippet playback()}
  <section class="sec" aria-labelledby="g-play">
    <h2 id="g-play">{t("游戏中")}</h2>
    {#if jit.active}
      <JitRow />
    {/if}
    <GamepadSettingRow />
    <RadialSettingRow />
    {@render subtitles()}
    {#if device.gameView || preview}
      <div class="row">
        <span class="t">{t("缩放")}</span>
        <SettingsSeg
          variant={phone ? "phone" : "page"}
          label={t("缩放")}
          value={prefs.scale}
          onpick={(v) => set("scale", v)}
          options={[
            { value: "fit", label: t("适应") },
            { value: "int", label: t("整数倍") },
          ]}
        />
      </div>
    {/if}
    <SettingsDisclosure collapsible={device.gameView || preview} label={t("画面效果")} value={pictureSummary(prefs.filter, prefs)}>
      <div class="row upscaling">
        <span class="t">{t("超分辨率")}</span>
        <UpscalingSelect value={prefs.filter} onpick={(v) => { if (v !== "inherit") set("filter", v); }} />
      </div>
      {#each displayEffects as { key, label, options } (key)}
        <div class="row upscaling">
          <span class="t">{t(label)}</span>
          <DisplaySelect label={t(label)} {options} value={prefs[key]} onpick={(v) => { if (v !== "inherit") set(key, v); }} />
        </div>
      {/each}
    </SettingsDisclosure>
    <div class="row">
      <span class="t">{t("快进键")}</span>
      <SettingsSeg
        variant={phone ? "phone" : "page"}
        label={t("快进键")}
        value={prefs.fastForward}
        onpick={(v) => set("fastForward", v)}
        options={[
          { value: "hold", label: t("按住") },
          { value: "toggle", label: t("切换") },
        ]}
      />
    </div>
    <div class="row">
      <span class="t">{t("切到后台时暂停")}</span>
      <SettingsSwitch {touch} label={t("切到后台时暂停")} checked={prefs.pauseInBackground} onchange={(v) => set("pauseInBackground", v)} />
    </div>
    <div class="row">
      <span class="t">{t("显示帧率")}</span>
      <SettingsSwitch {touch} label={t("显示帧率")} checked={prefs.showFps} onchange={(v) => set("showFps", v)} />
    </div>
    {#if touch}
      <div class="row">
        <span class="t two">
          <span>{t("隐藏控件")}</span>
          <span class="meta">{t(device.platform === "android" ? "使用返回手势或返回键呼出菜单" : "从屏幕左或右边缘向内滑呼出菜单")}</span>
        </span>
        <SettingsSwitch touch label={t("隐藏控件")} checked={prefs.hideControls} onchange={(v) => set("hideControls", v)} />
      </div>
    {/if}
  </section>
{/snippet}

<SectionPage layout="columns" title={t("设置")}>
  <div class="stack" {@attach holdColumns}>
    <section class="sec" aria-labelledby="g-look">
      <h2 id="g-look">{t("外观")}</h2>
      <button class="look" aria-label={t("外观")} onclick={() => nav.go({ name: "appearance" })}>
        <span class="swatch"></span>{t("界面风格")}
        <span class="style-name">{t(appearance.skin.label)}</span><Icon name="chevron-right" />
      </button>
      <button class="look" onclick={() => nav.go({ name: "cards" })}>
        <span class="t">{t("卡片与角标")}</span><Icon name="chevron-right" />
      </button>
    </section>

    {#if device.embedded}{@render playback()}{/if}
    <section class="sec" aria-labelledby="g-lib">
      <h2 id="g-lib">{t("游戏库")}</h2>
      {#if !device.embedded}{@render subtitles()}{/if}
      <button class="look" aria-label={t("封面刮削")} onclick={() => nav.go({ name: "covers" })}>
        <span class="t">{t("封面刮削")}</span><Icon name="chevron-right" />
      </button>
      <SettingsDisclosure label={t("资料源与账号")} value={t("自动获取 {0}/{1}", enabledSources, DEFAULT_SOURCE_ORDER.length)}>
        <SourceSettings {touch} standalone />
        <p class="credit">{t("资料来自 VNDB、NextMoe（鲲 Galgame 论坛）和 Bangumi")}</p>
      </SettingsDisclosure>
      <div class="row">
        <span class="t">{t("遮挡成人内容封面")}</span>
        <SettingsSwitch {touch} label={t("遮挡成人内容封面")} checked={prefs.blurAdult} onchange={(v) => set("blurAdult", v)} />
      </div>
      {#if touch}
        <div class="row">
          <span class="t">{t("双指缩放封面")}</span>
          <SettingsSwitch {touch} label={t("双指缩放封面")} checked={prefs.pinchZoom} onchange={(v) => set("pinchZoom", v)} />
        </div>
      {/if}
      <div class="row">
        <span class="t">{t("记录游玩时间")}</span>
        <SettingsSwitch {touch} label={t("记录游玩时间")} checked={prefs.trackPlayTime} onchange={(v) => set("trackPlayTime", v)} />
      </div>
      {#if playtimeTracking.failedTarget !== undefined}
        <div class="row" role="alert">
          <span class="t">{t("未能保存游玩时间记录设置。")}</span>
          <button class="quiet" onclick={retryTracking}>{t("重试")}</button>
        </div>
      {/if}
    </section>

    {#if preview}
      <section class="sec" aria-labelledby="g-roots">
        <h2 id="g-roots">{t("游戏库文件夹")}</h2>
        {#each general.roots as f (f.id)}
          <div class="row" transition:unfold>
            <span class="t two">
              <span class="path">{displayWinPath(f.path)}</span>
              <span class="meta">{general.rootMeta(f)}</span>
            </span>
            <button class="quiet" aria-label={t("移除 {0}", f.path)} onclick={() => general.removeRoot(f.id)}>
              {t("移除")}
            </button>
          </div>
        {/each}
        <div class="row">
          <button class="quiet" style="margin-left: var(--outdent)" onclick={() => nav.go({ name: "scan" })}>{t("添加文件夹…")}</button>
        </div>
      </section>
    {/if}
    {#if device.saveSets}
      <section class="sec" aria-labelledby="g-saves">
        <h2 id="g-saves">{t("存档与同步")}</h2>
        <SaveStorageSetting />
        {#if device.saveSync}
          <SaveSyncSetting />
        {/if}
      </section>
    {/if}

    <section class="sec" aria-labelledby="g-store">
      <h2 id="g-store">{t("存储")}</h2>
      <StorageUsage />
      <AndroidStorageSetting />
      <GameStorageSetting />
      {#if device.embedded}<ScreenshotStorageSetting />{/if}
      <WineEnvironmentSetting />
      <ClearCacheSetting />
      <CopyImportsSetting />
    </section>

    {#if device.embedded}
      <section class="sec" aria-labelledby="g-runtime">
        <h2 id="g-runtime">{t("游戏运行")}</h2>
        <button class="look" onclick={() => nav.go({ name: "advanced" })}>
          <Icon name="sliders" /><span class="t">{t("高级设置")}</span><Icon name="chevron-right" />
        </button>
        <button class="look" onclick={() => nav.go({ name: "diagnostics" })}>
          <Icon name="file" /><span class="t">{t("调试与诊断")}</span><Icon name="chevron-right" />
        </button>
      </section>
    {/if}

    {#if device.windowsNative}
      <WindowsCompanion />
      <WindowsTools />
    {/if}

    <section class="sec" aria-labelledby="g-fb">
      <h2 id="g-fb">{t("反馈与隐私")}</h2>
      <button class="look" onclick={() => nav.go({ name: "reports" })}>
        <Icon name="clock" /><span class="t">{t("报告记录")}</span><Icon name="chevron-right" />
      </button>
      {#if preview}
        <div class="row">
          <span class="t two">
            <span>{t("重置报告密钥")}</span>
            <span class="meta">{t("之后的报告无法与之前的关联")}</span>
          </span>
          <button class="quiet" onclick={() => (general.keyReset = true)} disabled={general.keyReset}>{general.keyReset ? t("已重置") : t("重置")}</button>
        </div>
      {/if}
      <div class="row" class:open={contentsOpen}>
        <span class="t">{t("报告包含哪些内容")}</span>
        <button
          class="quiet"
          aria-label={contentsOpen ? t("收起报告包含哪些内容") : t("查看报告包含哪些内容")}
          aria-expanded={contentsOpen}
          aria-controls="g-fb-contents"
          onclick={() => (contentsOpen = !contentsOpen)}
        >
          {contentsOpen ? t("收起") : t("查看")}
        </button>
      </div>
      {#if contentsOpen}
        <div id="g-fb-contents" class="contents" transition:slide={{ duration: motionMs("base") }}>
          <dl>
            {#each reportContents as c (c.label)}
              <dt>{t(c.label)}</dt>
              <dd>{t(c.note)}</dd>
            {/each}
          </dl>
          <p>{t("不含文件路径、用户名、截图和存档")}</p>
        </div>
      {/if}
    </section>

    {@render aboutEntry()}
  </div>
</SectionPage>

<style>
  .look {
    all: unset; box-sizing: border-box; cursor: pointer; display: flex; align-items: center;
    gap: 10px; width: 100%; min-height: var(--row-height); font-size: var(--row-size); border-radius: 10px;
  }
  .look:focus-visible { outline: 2px solid var(--accent); }
  .look:hover { color: var(--accent); }
  .swatch { width: 21px; height: 21px; background: var(--accent-fill); border-radius: 50%; }
  .style-name { margin-left: auto; color: var(--fg2); }
  .sec h2 {
    margin: 0 0 4px;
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
    flex-wrap: wrap;
  }
  :global([data-device="phone"]) .row { flex-wrap: nowrap; }
  :global([data-device="phone"]) .row.upscaling {
    gap: 6px;
  }
  :global([data-device="phone"]) .row.upscaling .t {
    flex-shrink: 0;
    max-width: 40%;
  }
  :global([data-device="phone"]) .t { flex-basis: auto; }
  :global([data-device="phone"]) .quiet:active { background: var(--field); }
  :global([data-device="phone"]) .contents dl { grid-template-columns: 72px 1fr; column-gap: 12px; }
  .credit { margin: 6px 0 4px; font-size: 11px; line-height: 1.5; color: var(--fg3); }
  .row.open {
    border-bottom-color: transparent;
  }
  .t {
    flex: 1 1 200px;
    min-width: 0;
    font-size: var(--row-size);
  }
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .path {
    font-family: var(--font-mono);
    font-size: 13px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  /* The board's quiet button: a taller pill than the shared one. */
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
  .quiet:focus-visible {
    outline-offset: 2px;
  }
  .quiet[disabled] {
    cursor: default;
    color: var(--fg3);
    background: transparent;
  }

  .contents {
    padding: 4px 16px 14px;
    margin-bottom: 0;
    border-radius: 12px;
    background: var(--field);
    font-size: 13px;
  }
  .contents dl {
    display: grid;
    grid-template-columns: auto 1fr;
    column-gap: 20px;
    row-gap: 8px;
    margin: 12px 0 0;
  }
  .contents dt {
    color: var(--fg2);
  }
  .contents dd {
    margin: 0;
    color: var(--fg3);
  }
  .contents p {
    margin: 12px 0 0;
    font-size: 12px;
    color: var(--fg3);
  }

  .about-entry {
    gap: 13px;
    padding: 4px 0;
  }
  .about-copy {
    flex: 1 1 auto;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .about-name {
    font-size: 15px;
    font-weight: 600;
    line-height: 1.2;
  }
  .meta.has-update {
    color: var(--accent);
    font-weight: 500;
  }
  .update-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--accent-fill);
    flex: none;
  }

</style>
