<script lang="ts">
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import SubtitleAppearance from "../components/SubtitleAppearance.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
</script>

{#if device.phone}
  <PhoneSettingsHeader label={t("返回设置")} />
{/if}
<main class="scroll">
  <div class="page" class:phone={device.phone}>
    {#if !device.phone}
      <button class="quiet back" aria-label={t("返回设置")} onclick={() => nav.back()}>
        <Icon name="chevron-left" size={15} />{t("返回")}
      </button>
    {/if}
    <h1>{t("字幕与翻译")}</h1>
    <p>{t("在暂停菜单中开启字幕、选择文本来源或输入 H-Code。")}</p>
    <h2>{t("字幕外观")}</h2>
    <SubtitleAppearance />
  </div>
</main>

<style>
  main { flex: 1; min-height: 0; overflow: auto; }
  .page {
    max-width: 760px;
    box-sizing: border-box;
    margin: 0 auto;
    padding: 36px 32px 56px;
  }
  .phone {
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 56px) calc(var(--safe-left) + 20px);
  }
  .back { display: inline-flex; align-items: center; gap: 4px; margin: 0 0 10px -8px; }
  h1 { margin: 0; font-size: 26px; line-height: 1.25; font-weight: 600; }
  p { margin: 8px 0 24px; font-size: 14px; line-height: 1.5; color: var(--fg2); }
  h2 { margin: 0 0 4px; font-size: 12px; font-weight: 500; color: var(--fg3); letter-spacing: 0.06em; }
</style>
