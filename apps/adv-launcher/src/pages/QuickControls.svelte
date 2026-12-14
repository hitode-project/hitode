<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { nav } from "../lib/nav.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import RadialEditor from "../components/RadialEditor.svelte";
  import { radialPageTitle } from "../lib/radial-settings";
  import Icon from "../components/Icon.svelte";

  let picking = $state(false);
</script>

<div class="screen" class:phone={device.phone}>
  {#if device.phone && !picking}
    <PhoneSettingsHeader label={t("返回设置")} />
  {/if}
  <main class="scroll" class:picker-active={device.phone && picking}>
    <div class="page" class:picker-page={device.phone && picking}>
      {#if !device.phone}
        <button
          class="quiet back"
          onclick={() => {
            if (!nav.requestBack()) nav.back();
          }}
        >
          <Icon name="chevron-left" size={15} />{t("返回")}
        </button>
      {/if}
      {#if !(device.phone && picking)}
        <h1>{t(radialPageTitle())}</h1>
        <p class="sub">{t("所有游戏共用这一份；在游戏的暂停菜单里可以给单个游戏另设。")}</p>
      {/if}
      <RadialEditor onpickingchange={(v) => (picking = v)} />
    </div>
  </main>
</div>

<style>
  .screen {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  main {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
  }
  main.picker-active {
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .page {
    box-sizing: border-box;
    max-width: 640px;
    margin: 0 auto;
    padding: 36px 32px 56px;
  }
  .phone .page {
    max-width: 640px;
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 32px)
      calc(var(--safe-left) + 20px);
  }
  .phone .page.picker-page {
    flex: 1 1 0;
    min-height: 0;
    width: 100%;
    padding: var(--safe-top) var(--safe-right) var(--safe-bottom) var(--safe-left);
    display: flex;
    flex-direction: column;
  }
  .back {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin: 0 0 10px -8px;
  }
  h1 {
    margin: 0 0 20px;
    font-size: 26px;
    line-height: 1.25;
    font-weight: 600;
    letter-spacing: -0.01em;
  }
  .sub {
    margin: -12px 0 20px;
    font-size: 13px;
    color: var(--fg3);
  }
  .phone h1 {
    font-size: 26px;
    margin: 4px 0 16px;
  }
</style>
