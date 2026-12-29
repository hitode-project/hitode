<script lang="ts">
  import { onMount, type Snippet } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import { revealControl } from "../lib/reduced-motion";

  let { title, focus, busy, error, notice, done, onclose, children, actions }: {
    title: string;
    focus: string;
    busy: boolean;
    error: string;
    notice: string;
    done: boolean;
    onclose: () => void;
    children: Snippet;
    actions: Snippet;
  } = $props();
  let panel: HTMLElement;
  let close: HTMLButtonElement;

  onMount(() => {
    const first = panel.querySelector<HTMLElement>(focus) ?? panel;
    revealControl(first, panel.offsetHeight < window.innerHeight * 0.75 ? panel : first);
    function escape(event: KeyboardEvent) {
      if (event.key !== "Escape" || event.isComposing || event.defaultPrevented) return;
      event.preventDefault();
      event.stopPropagation();
      if (!busy) onclose();
    }
    const node = panel;
    node.addEventListener("keydown", escape);
    return () => node.removeEventListener("keydown", escape);
  });

  let focused = false;
  $effect(() => {
    if (done && !busy && !focused) {
      focused = true;
      close.focus({ preventScroll: true });
    }
  });
</script>

<div class="pair-card" role="group" aria-label={title} tabindex="-1" bind:this={panel}>
  <h3 class="editor-title">{title}</h3>
  {#if !done}{@render children()}{/if}
  {#if error}<p class="alert" role="alert">{error}</p>{/if}
  {#if notice}<p class="status" role="status">{notice}</p>{/if}
  <div class="actions">
    {#if !done}{@render actions()}{/if}
    <button class="quiet" bind:this={close} disabled={busy} onclick={onclose}>{done ? t("关闭") : t("取消")}</button>
  </div>
</div>

<style>
  .pair-card {
    margin-top: 10px;
    overflow-wrap: anywhere;
    padding: 14px 16px;
    border-radius: 12px;
    background: var(--pop);
    border: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .editor-title {
    margin: 0;
    font-size: var(--text-lead);
    color: var(--fg);
    overflow-wrap: anywhere;
  }
  .pair-card:focus-within { border-color: var(--accent); }
  .alert,
  .status {
    margin: 0;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    font-size: 13px;
  }
  .alert {
    color: var(--danger);
  }
  .status {
    color: var(--fg2);
  }
  .actions { display: flex; flex-wrap: wrap; gap: 8px; }
  .actions :global(.primary) { min-height: 44px; padding-inline: 16px; border-radius: var(--radius-pill); }
</style>
