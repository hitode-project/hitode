<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import { nav } from "../lib/nav.svelte";
  import { selectSheet } from "../lib/select-sheet.svelte";

  // The app's bottom sheet for every `<select>` on Android (see select-sheet.svelte.ts).

  $effect(() => selectSheet.install());

  const open = $derived(selectSheet.open);

  $effect(() => {
    if (!open) return;
    return nav.onBack(() => {
      selectSheet.close();
      return true;
    });
  });

  let sheet = $state<HTMLElement>();
  $effect(() => {
    if (!open || !sheet) return;
    const current = sheet.querySelector<HTMLElement>(".si.on") ?? sheet.querySelector<HTMLElement>(".si:not(:disabled)");
    current?.scrollIntoView({ block: "center" });
    // A touch-opened sheet keeps focus on itself, so no focus ring shows
    // until the keyboard moves it.
    (open.keyboard ? current : sheet)?.focus({ preventScroll: true });
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      selectSheet.close();
    }
  }
</script>

{#if open}
  <div class="ss">
    <button class="scrim" aria-label={t("关闭")} onclick={() => selectSheet.close()}></button>
    <div class="sheet" role="dialog" aria-modal="true" aria-label={open.title || t("选择")} tabindex="-1" bind:this={sheet} {onkeydown}>
      <div class="grab-area" aria-hidden="true"><div class="grab"></div></div>
      {#if open.title}<div class="name">{open.title}</div>{/if}
      <div role="listbox" aria-label={open.title || t("选择")} class="items">
        {#each open.options as option, i (i)}
          <button
            class="si"
            class:on={option.value === open.value}
            role="option"
            aria-selected={option.value === open.value}
            disabled={option.disabled}
            onclick={() => selectSheet.pick(option.value)}
          >
            <span class="label">{option.label}</span>
            <span class="ck"><Icon name="check" size={20} stroke={1.7} /></span>
          </button>
        {/each}
      </div>
      <button class="cancel" onclick={() => selectSheet.close()}>{t("取消")}</button>
    </div>
  </div>
{/if}

<style>
  .ss {
    display: contents;
    --sheet: #ffffff;
    --press: rgba(24, 24, 22, 0.06);
    --scrim: rgba(0, 0, 0, 0.32);
  }
  :global(:root[data-theme="dark"]) .ss {
    --sheet: #1e1e20;
    --press: rgba(255, 255, 255, 0.06);
    --scrim: rgba(0, 0, 0, 0.55);
  }
  .scrim {
    all: unset;
    position: fixed;
    inset: 0;
    z-index: 1000;
    background: var(--scrim);
    animation: fade 0.2s ease-out;
  }
  .sheet {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 1001;
    box-sizing: border-box;
    max-height: min(70%, calc(100% - var(--safe-top) - 8px));
    display: flex;
    flex-direction: column;
    padding: 6px max(10px, var(--safe-right)) max(var(--safe-bottom), 16px) max(10px, var(--safe-left));
    border-radius: 22px 22px 0 0;
    background: var(--sheet);
    color: var(--fg);
    box-shadow: 0 -10px 40px rgba(0, 0, 0, 0.25);
    outline: none;
    animation: up 0.26s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  @keyframes up {
    from {
      transform: translateY(100%);
    }
    to {
      transform: none;
    }
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  .grab-area {
    display: grid;
    place-items: center;
    min-height: 15px;
  }
  .grab {
    width: 36px;
    height: 5px;
    border-radius: 3px;
    background: var(--line);
  }
  .name {
    flex: 0 0 auto;
    height: 36px;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 0 14px;
    font-size: 13px;
    color: var(--fg3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .items {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
    scrollbar-width: none;
    display: flex;
    flex-direction: column;
  }
  .si {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    gap: 14px;
    width: 100%;
    min-height: 52px;
    padding: 0 14px;
    border-radius: 12px;
    font-size: 16px;
    color: var(--fg);
    cursor: pointer;
  }
  .si.on,
  .si:active:not(:disabled) {
    background: var(--press);
  }
  .si:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .si:disabled {
    color: var(--fg3);
    cursor: default;
  }
  .si.on {
    font-weight: 500;
  }
  .label {
    flex: 1 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .ck {
    flex: 0 0 auto;
    display: grid;
    color: var(--accent);
    opacity: 0;
  }
  .si.on .ck {
    opacity: 1;
  }
  .cancel {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 52px;
    margin-top: 8px;
    border-radius: 26px;
    background: var(--field);
    font-size: 16px;
    cursor: pointer;
  }
  .cancel:active {
    background: var(--press);
  }
</style>
