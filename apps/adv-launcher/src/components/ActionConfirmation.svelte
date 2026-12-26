<script lang="ts" module>
  export type Confirmation = { text: string; label: string; act: () => Promise<void> };
</script>

<script lang="ts">
  import { onMount } from "svelte";
  import { returnFocus } from "../lib/dialog-focus";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  let { request, busy, onclose }: { request: Confirmation; busy: boolean; onclose: () => void } = $props();
  let dialog: HTMLDialogElement;

  onMount(() => {
    const restore = returnFocus(dialog);
    dialog.showModal();
    const off = nav.onBack(() => {
      onclose();
      return true;
    }, () => dialog);
    return () => {
      off();
      dialog.close();
      restore();
    };
  });

  function confirm() {
    if (busy) return;
    const { act } = request;
    onclose();
    void act();
  }
</script>

<dialog bind:this={dialog} role="alertdialog" aria-label={t("确认操作")} aria-describedby="confirm-text"
  oncancel={(e) => { e.preventDefault(); onclose(); }}>
  <p id="confirm-text">{request.text}</p>
  <div class="actions">
    <button class="secondary" data-pad-default onclick={onclose}>{t("取消")}</button>
    <button class="primary" disabled={busy} onclick={confirm}>{request.label}</button>
  </div>
</dialog>

<style>
  dialog {
    box-sizing: border-box;
    width: min(440px, calc(100% - 32px));
    padding: var(--section-padding);
    color: var(--fg);
    background: var(--pop);
    border: 0;
    border-radius: var(--dialog-radius);
    box-shadow: var(--dialog-shadow);
  }
  dialog::backdrop { background: var(--scrim); }
  p { margin: 0; line-height: 1.6; overflow-wrap: anywhere; }
  .actions { display: flex; justify-content: flex-end; flex-wrap: wrap; gap: var(--inline-gap); margin-top: var(--section-gap); }
  .primary { background: var(--danger); }
  :global(:root[data-theme="dark"]) .primary { color: var(--bg); }
</style>
