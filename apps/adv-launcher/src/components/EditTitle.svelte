<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { portal } from "../lib/portal";
  import type { Game } from "../lib/types";

  let { game, onclose }: { game: Game; onclose: () => void } = $props();
  let title = $state(untrack(() => game.title));
  let error = $state("");
  let saving = $state(false);
  let input = $state<HTMLInputElement>();

  onMount(() => {
    input?.focus({ preventScroll: true });
    input?.select();
  });

  function dismiss() {
    if (!saving) onclose();
  }

  $effect(() => nav.onBack(() => { dismiss(); return true; }));

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (saving || !title.trim()) return;
    saving = true;
    error = "";
    try {
      await library.rename(game.id, title.trim());
      onclose();
    } catch (e) {
      error = String(e);
    } finally {
      saving = false;
    }
  }
</script>

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      dismiss();
    }
  }}
/>

<div class="backdrop" use:portal>
  <button type="button" class="scrim" aria-label={t("关闭")} onclick={dismiss}></button>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="edit-title-heading">
    <form onsubmit={save}>
      <header class="head">
        <h2 id="edit-title-heading">{t("编辑标题")}</h2>
        <button type="button" class="icon-btn" aria-label={t("关闭")} disabled={saving} onclick={dismiss}>
          <Icon name="close" stroke={1.5} />
        </button>
      </header>
      <div class="body">
        <label class="label">
          <span>{t("标题")}</span>
          <span class="field input-wrap">
            <input bind:this={input} lang="ja" bind:value={title} disabled={saving} required />
          </span>
        </label>
        {#if error}<p class="error" role="alert">{error}</p>{/if}
      </div>
      <footer class="actions">
        <button type="button" class="quiet" onclick={dismiss} disabled={saving}>{t("取消")}</button>
        <button class="primary" disabled={saving || !title.trim()}>{t("保存")}</button>
      </footer>
    </form>
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: grid;
    place-items: center;
    padding: 20px;
  }
  .scrim {
    all: unset;
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.42);
    animation: fade 0.16s ease;
  }
  .dialog {
    position: relative;
    width: min(420px, calc(100vw - 32px));
    background: var(--pop);
    color: var(--fg);
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08);
    overflow: hidden;
    animation: pop 0.18s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 18px 14px 14px 22px;
    border-bottom: 1px solid var(--line);
  }
  h2 {
    margin: 0;
    font-size: 16px;
    line-height: 1.35;
    font-weight: 600;
  }
  .body {
    padding: 18px 22px;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .label {
    display: flex;
    flex-direction: column;
    gap: 8px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.04em;
  }
  .input-wrap {
    height: 40px;
    padding: 0 12px;
    border-radius: 10px;
  }
  .input-wrap:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .input-wrap input {
    font-size: 14px;
    color: var(--fg);
  }
  .error {
    margin: 0;
    padding: 8px 12px;
    border-radius: 9px;
    background: color-mix(in srgb, var(--danger) 10%, transparent);
    color: var(--danger);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 8px;
    padding: 12px 22px 18px;
    border-top: 1px solid var(--line);
  }
  .actions .quiet {
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    display: inline-flex;
    align-items: center;
  }
  .actions .primary {
    height: 36px;
    padding: 0 18px;
    border-radius: 18px;
  }
  @keyframes fade {
    from { opacity: 0; }
    to { opacity: 1; }
  }
  @keyframes pop {
    from { opacity: 0; transform: translateY(6px) scale(0.98); }
    to { opacity: 1; transform: none; }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .dialog {
      animation: none;
    }
  }
</style>
