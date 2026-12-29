<script lang="ts">
  import { expand } from "../lib/transitions";
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { onMount } from "svelte";
  import { invokeHost, onHostEvent } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import WindowsObserver from "./WindowsObserver.svelte";

  type Preferences = {
    background: boolean;
    observe: boolean;
    startup: boolean;
    notifications: boolean;
  };
  let prefs = $state<Preferences>();
  let busy = $state(false);
  let failed = $state(false);
  let heading: HTMLElement;
  let startupDisabled = $state(false);

  $effect(() => {
    if (!startupDisabled) return;
    const timer = setTimeout(() => startupDisabled = false, 5000);
    return () => clearTimeout(timer);
  });

  async function update(preferences?: Preferences) {
    busy = true;
    failed = false;
    startupDisabled = false;
    const disablingStartup = preferences?.background === false && prefs?.startup;
    try {
      prefs = await invokeHost<Preferences>("windows_companion", { preferences });
      startupDisabled = !!disablingStartup && !prefs.startup;
    } catch {
      failed = true;
    } finally {
      busy = false;
    }
  }

  function set(key: keyof Preferences, enabled: boolean) {
    if (!prefs || busy) return;
    const next = { ...prefs, [key]: enabled };
    if (!next.background) next.startup = false;
    void update(next);
  }

  onMount(() => {
    if (nav.visit.focusCompanion) {
      nav.visit.focusCompanion = false;
      requestAnimationFrame(() => revealControl(heading));
    }
    const unlisten = onHostEvent<Preferences>("windows_companion_changed", (value) => {
      prefs = value;
    });
    void update();
    return unlisten;
  });
</script>

{#snippet choice(key: keyof Preferences, label: string)}
  {#if prefs}
    <div class="row" transition:expand>
      <span>{label}</span>
      <SettingsSwitch {label} checked={prefs[key]} onchange={(value) => set(key, value)} />
    </div>
  {/if}
{/snippet}

<section class="sec" aria-labelledby="g-companion" aria-busy={busy}>
  <h2 id="g-companion" bind:this={heading} tabindex="-1">{t("后台运行与存档追踪")}</h2>
  <fieldset disabled={busy}>
    {@render choice("background", t("关闭窗口后留在托盘"))}
    {#if startupDisabled}<p role="status">{t("已同时关闭登录时后台启动。")}</p>{/if}
    {#if prefs?.background}
      {@render choice("startup", t("登录 Windows 时在后台启动"))}
    {/if}
    {@render choice("observe", t("识别在 Hitode 外启动的游戏"))}
    {#if prefs?.observe}
      <p transition:expand>{t("仅识别在本机通过资源管理器、Steam 等启动的已入库游戏。启动时不覆盖存档，退出后按设置同步到其他设备。")}</p>
    {/if}
    {@render choice("notifications", t("显示存档同步通知"))}
  </fieldset>
  {#if failed}
    <p role="alert">
      {t("无法更新后台运行设置。")}
      <button class="quiet" onclick={() => void update()}>{t("重试")}</button>
    </p>
  {/if}
  <WindowsObserver />
</section>

<style>
  h2 {
    margin: 0 0 4px;
    font-size: var(--text-caption);
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  fieldset { border: 0; padding: 0; margin: 0; min-width: 0; }
  .row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: var(--form-gap);
    min-height: var(--setting-row-height);
    font-size: var(--text-lead);
    border-bottom: 1px solid var(--line);
  }
  p { margin: 6px 0 4px; font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); }
</style>
