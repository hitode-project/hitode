<script lang="ts">
  import { flushSync } from "svelte";
  import { MediaQuery } from "svelte/reactivity";
  import { slide } from "svelte/transition";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { BACKDROPS, IMMERSIVE_BACKGROUNDS, SKINS } from "../lib/skins";
  import { appearance, prefs, type Prefs } from "../lib/prefs.svelte";
  import { setPref as set } from "../lib/settings-form.svelte";
  import SettingsAccent from "./SettingsAccent.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";

  let { phone = false }: { phone?: boolean } = $props();
  const variant = $derived(phone ? "phone" : "page");
  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");

  function setVisual<K extends keyof Prefs>(key: K, value: Prefs[K]) {
    if (prefs[key] === value) return;
    if (reduced.current || typeof document === "undefined" || !document.startViewTransition) {
      set(key, value);
      return;
    }
    document.startViewTransition(() => {
      set(key, value);
      flushSync();
    });
  }
</script>

<div class="appearance" class:phone>
  <div class="styles" role="group" aria-label={t("界面风格")}>
    {#each SKINS as skin}
      <button class="choice" aria-pressed={skin.id === appearance.skin.id} onclick={() => setVisual("skin", skin.id)}>
        <span aria-hidden="true" class="preview {skin.layout}">
          {#each [1,2,3,4,5,6] as i}<i style:--i={i}></i>{/each}
        </span>
        {t(skin.label)}
      </button>
    {/each}
  </div>
  <div class="row">
    <span>{t("主题")}</span>
    <SettingsSeg
      {variant}
      label={t("主题")}
      value={prefs.theme}
      onpick={(v) => setVisual("theme", v)}
      options={[
        { value: "system", label: t("自动") },
        { value: "light", label: t("浅色") },
        { value: "dark", label: t("深色") },
      ]}
    />
  </div>
  <div class="row">
    <span>{t("语言")}</span>
    <SettingsSeg
      {variant}
      label={t("语言")}
      value={prefs.language}
      onpick={(v) => set("language", v)}
      options={[
        { value: "auto", label: t("自动"), lang: "zh-CN" },
        { value: "zh", label: t("中文"), lang: "zh-CN" },
        { value: "ja", label: t("日本語"), lang: "ja" },
        { value: "en", label: "English", lang: "en" },
      ]}
    />
  </div>
  <div class="row">
    <span>{t("强调色")}</span>
    <SettingsAccent touch={phone || device.touch} />
  </div>
  {#if appearance.skin.layout === "immersive"}
    <div class="row" transition:slide={{ duration: reduced.current ? 0 : 180 }}>
      <span>{t("背景")}</span>
      <SettingsSeg {variant} label={t("背景")} value={prefs.immersiveBackground}
        options={IMMERSIVE_BACKGROUNDS.map(([value, label]) => ({ value, label: t(label) }))}
        onpick={(v) => set("immersiveBackground", v)} />
    </div>
  {:else if appearance.skin.layout === "collage"}
    <div class="row" transition:slide={{ duration: reduced.current ? 0 : 180 }}>
      <span>{t("摆整齐")}</span>
      <SettingsSwitch label={t("摆整齐")} checked={prefs.tidyCollage}
        touch={phone || device.touch} onchange={(v) => set("tidyCollage", v)} />
    </div>
  {:else if appearance.skin.backdrops}
    <div class="row" transition:slide={{ duration: reduced.current ? 0 : 180 }}>
      <span>{t("背景")}</span>
      <div class="backgrounds" role="group" aria-label={t("背景")}>
        {#each BACKDROPS as [value, label] (value)}
          <button aria-pressed={prefs.backdrop === value} onclick={() => setVisual("backdrop", value)}>
            <span style:background={`var(--bg-${value})`}></span>
            {t(label)}
          </button>
        {/each}
      </div>
    </div>
  {/if}
  <div class="row">
    <span>{t("卡片文字")}</span>
    <SettingsSeg
      {variant}
      label={t("卡片文字")}
      value={prefs.cardText}
      onpick={(v) => set("cardText", v)}
      options={[
        { value: "left", label: t("左对齐") },
        { value: "center", label: t("居中") },
        { value: "hidden", label: t("隐藏") },
      ]}
    />
  </div>
  <div class="row">
    <span>{t("不可用时淡化卡片")}</span>
    <SettingsSwitch label={t("不可用时淡化卡片")} checked={prefs.dimOfflineCards}
      touch={phone || device.touch} onchange={(v) => set("dimOfflineCards", v)} />
  </div>
</div>

<style>
  .appearance { max-width: 800px; margin: auto; font-size: 14px; container-type: inline-size; }
  .appearance :global(.seg) { max-width: 100%; box-sizing: border-box; flex-wrap: wrap; }
  @container (max-width: 280px) {
    .row :global(.seg:has(button:nth-child(4))) {
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      width: 100%;
      border-radius: 18px;
    }
  }
  .phone { font-size: 15px; }
  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 10px;
    min-height: 56px;
    padding: 10px 0;
    box-sizing: border-box;
    border-bottom: 1px solid var(--line);
  }
  :global([data-panels="cards"]) .backgrounds { width: 100%; }
  :global([data-panels="cards"]) .backgrounds span { height: 44px; border-radius: 14px; }
  .backgrounds {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 10px;
    width: min(100%, 336px);
  }
  .phone .backgrounds { width: 100%; }
  button {
    all: unset;
    font-size: 12px;
    color: var(--fg2);
    text-align: center;
    cursor: pointer;
  }
  .backgrounds button span {
    display: block;
    height: 34px;
    border-radius: 10px;
    box-shadow: inset 0 0 0 1px var(--line);
    margin: 3px 3px 7px;
  }
  button[aria-pressed="true"] span, button:focus-visible span {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .row:last-child { border: none; }
  .styles { display: grid; grid-template-columns: repeat(4, minmax(0,1fr)); gap: 16px; margin: 6px 0 20px; }
  .choice { font-weight: 600; font-size: 14px; }
  .choice[aria-pressed=true] { color: var(--accent); }
  .styles .preview {
    width:100%; margin: 3px 0 9px;
    display: grid; position: relative; grid-template-columns: repeat(3,1fr); grid-template-rows:repeat(2,1fr); gap: 7%; aspect-ratio: 1.64;
    background: var(--field); padding: 8% 14%; border-radius: 13px; overflow: hidden; box-sizing: border-box;
  }
  i { background: linear-gradient(145deg, oklch(.89 .09 calc(var(--i)*58)), oklch(.55 .16 calc(var(--i)*58 + 45))); border-radius: 14%; }
  .styles .floating, .styles .immersive { background: linear-gradient(144deg,#a8d8ff,#ffe1ca); }
  .styles .floating, .styles .split { padding-left: 24%; padding-right: 9%; }
  .preview::before, .preview::after { content: ""; position: absolute; border-radius: 10px; background: #fff; }
  .floating::before { inset: 14% auto 14% 5%; width: 12%; }
  .floating::after { inset: auto 4% 6% 51%; height: 16%; }
  .split::before { inset: 0 81% 0 0; border-radius: 0; background: var(--line); }
  .immersive i { display: none; }
  .immersive i:first-child { display: block; position: absolute; inset: 10% 54% 23% 16%; border-radius: 9%; }
  .immersive::after { inset: 41% 12% auto 53%; height: 12%; background: var(--accent-fill); box-shadow: 0 -1em 0 -.18em #364857; }
  .immersive::before { inset: auto 10% 5%; height: 14%; background: repeating-linear-gradient(90deg,#fff 0 9%,transparent 9% 11%); }
  .styles .collage { background: #ffdce9; padding: 7% 10% 13%; gap: 0; }
  .collage i { border: 2px solid white; rotate: -7deg; }
  .collage i:nth-child(even) { rotate: 6deg; }
  .collage::after { inset: auto 6% 6%; height: 13%; background: #b94284; }
  :global(:root[data-theme="dark"]) .styles .floating,
  :global(:root[data-theme="dark"]) .styles .immersive {
    background: linear-gradient(144deg, #273b5c, #3b2d47);
  }
  :global(:root[data-theme="dark"]) .preview::before,
  :global(:root[data-theme="dark"]) .preview::after {
    background: rgba(255, 255, 255, 0.22);
  }
  :global(:root[data-theme="dark"]) .immersive::after {
    background: var(--accent-fill);
    box-shadow: 0 -1em 0 -.18em #dce5f2;
  }
  :global(:root[data-theme="dark"]) .styles .collage {
    background: #232445;
  }
  :global(:root[data-theme="dark"]) .collage i {
    border-color: #d0c6db;
  }
  :global(:root[data-theme="dark"]) .collage::after {
    background: #bb4080;
  }
  @container (max-width: 520px) { .styles {grid-template-columns: repeat(2,minmax(0,1fr)); gap: 12px;} }
</style>
