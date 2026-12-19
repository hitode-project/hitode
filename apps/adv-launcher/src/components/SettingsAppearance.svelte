<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { BACKDROPS, SKINS } from "../lib/skins";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { setPref as set } from "../lib/settings-form.svelte";
  import SettingsAccent from "./SettingsAccent.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";

  let { phone = false }: { phone?: boolean } = $props();
  const variant = $derived(phone ? "phone" : "page");
</script>

<div class="appearance" class:phone>
  <div class="row">
    <span>{t("界面风格")}</span>
    <SettingsSeg
      {variant}
      label={t("界面风格")}
      value={appearance.skin.id}
      onpick={(v) => set("skin", v)}
      options={SKINS.map(({ id, label }) => ({ value: id, label: t(label) }))}
    />
  </div>
  <div class="row">
    <span>{t("主题")}</span>
    <SettingsSeg
      {variant}
      label={t("主题")}
      value={prefs.theme}
      onpick={(v) => set("theme", v)}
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
  {#if appearance.skin.backdrops}
    <div class="row">
      <span>{t("背景")}</span>
      <div class="backgrounds" role="group" aria-label={t("背景")}>
        {#each BACKDROPS as [value, label] (value)}
          <button aria-pressed={prefs.backdrop === value} onclick={() => set("backdrop", value)}>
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
  .appearance { font-size: 14px; container-type: inline-size; }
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
  button span {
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
</style>
