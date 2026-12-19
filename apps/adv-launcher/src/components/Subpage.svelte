<script lang="ts">
  import type { Snippet } from "svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { activeSkin } from "../lib/prefs.svelte";
  import Icon from "./Icon.svelte";
  import PhoneSettingsHeader from "./PhoneSettingsHeader.svelte";

  interface Props {
    title: string;
    backLabel?: string;
    summary?: string;
    /** Separate cards for grouped forms, one surface for a single list. */
    grouped?: boolean;
    /** A phone key picker takes over the page without remounting the editor. */
    picking?: boolean;
    children: Snippet;
  }

  let { title, backLabel, summary, grouped = false, picking = false, children }: Props = $props();
  const floating = $derived(activeSkin().layout === "floating");
  const fullscreen = $derived(device.phone && picking);
</script>

{#if device.phone && !fullscreen}
  <PhoneSettingsHeader label={backLabel ?? t("返回")} {title} />
{/if}
<main class="scroll" class:fullscreen aria-label={title}>
  <div class="subpage" class:phone={device.phone} class:floating>
    {#if !fullscreen && (!device.phone || !floating || summary)}
      <header>
        {#if !device.phone}
          <button
            class="quiet back"
            aria-label={backLabel ?? t("返回")}
            onclick={() => { if (!nav.requestBack()) nav.back(); }}
          >
            <Icon name="chevron-left" size={floating ? 20 : 15} />
            {#if !floating}{t("返回")}{/if}
          </button>
        {/if}
        {#if !device.phone || !floating}<h1>{title}</h1>{/if}
        {#if summary}<span class="summary">{summary}</span>{/if}
      </header>
    {/if}
    <div class="contents" class:grouped class:settings-groups={grouped} class:section-grid={grouped} class:theme-panel={!grouped && !fullscreen}>
      {@render children()}
    </div>
  </div>
</main>

<style>
  main { flex: 1 1 0; min-height: 0; overflow: auto; }
  .subpage {
    box-sizing: border-box;
    max-width: 640px;
    margin: 0 auto;
    padding: 36px 32px calc(56px + var(--safe-bottom));
  }
  header {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    align-items: center;
    gap: 10px;
    margin-bottom: 20px;
  }
  .back {
    grid-column: 1 / -1;
    justify-self: start;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin-left: -8px;
  }
  h1 { margin: 0; font-size: 26px; line-height: 1.25; font-weight: 600; letter-spacing: -.01em; }
  .summary { font-size: 13px; color: var(--fg2); font-variant-numeric: tabular-nums; }
  .contents { display: contents; }
  .grouped { display: flex; flex-direction: column; gap: 20px; }
  .floating { max-width: var(--page-width); container-type: inline-size; }
  .floating header { display: flex; gap: 16px; }
  .floating .back {
    width: 48px;
    height: 48px;
    margin: 0;
    padding: 0;
    justify-content: center;
    border-radius: 50%;
    color: var(--fg);
    background: var(--glass-fill);
    -webkit-backdrop-filter: var(--glass-blur);
    backdrop-filter: var(--glass-blur);
    box-shadow: var(--glass-shadow);
  }
  .floating .back:hover { background: var(--panel); }
  .floating .summary { margin-left: auto; color: var(--accent); font-weight: 600; }
  .floating .theme-panel { display: block; padding: var(--section-padding, 24px); }
  .phone {
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 32px) calc(var(--safe-left) + 20px);
  }
  .phone.floating {
    padding: 4px calc(var(--safe-right) + 16px) calc(var(--safe-bottom) + 28px) calc(var(--safe-left) + 16px);
  }
  .phone.floating .grouped { gap: 16px; }
  .phone.floating header { margin: 0 0 10px; }
  .fullscreen, .fullscreen .subpage {
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  .fullscreen .subpage {
    flex: 1 1 0;
    min-height: 0;
    width: 100%;
    padding: var(--safe-top) var(--safe-right) var(--safe-bottom) var(--safe-left);
  }
  .fullscreen .contents { display: contents; }
</style>
