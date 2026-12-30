<script lang="ts">
  import { onDestroy } from "svelte";
  import { t } from "../lib/i18n.svelte";

  let { label, value = $bindable(), read, busy, onerror, readonly = false }: {
    label: string;
    value: string;
    read?: (() => Promise<string | null>) | undefined;
    busy: boolean;
    onerror: (message: string) => void;
    readonly?: boolean;
  } = $props();

  let visible = $state(false);
  let revealed = $state<string | null>(null);
  let copied = $state(false);
  let request = 0;
  const stored = $derived(!value && !!read);

  function clear() {
    request++;
    revealed = null;
    copied = false;
  }
  onDestroy(clear);

  async function show(copy: boolean) {
    if (!copy && (!stored || revealed)) {
      clear();
      visible = stored ? false : !visible;
      return;
    }
    const current = ++request;
    try {
      const text = value || revealed || await read?.();
      if (current !== request || !text) return;
      if (copy) {
        await navigator.clipboard.writeText(text);
        if (current === request) copied = true;
      } else revealed = text;
    } catch (e) {
      if (current === request) onerror(copy ? t("无法写入剪贴板，请手动复制") : String(e));
    }
  }
</script>

<div class="secret">
  <label>
    {label}
    <input class="field" type={visible && !stored ? "text" : "password"} {readonly} disabled={busy}
      spellcheck="false" autocomplete="new-password" bind:value oninput={clear}
      placeholder={read ? t("已保存（留空保持不变）") : ""} />
  </label>
  <button type="button" class="quiet" disabled={busy} onclick={() => show(false)}>
    {(stored ? revealed : visible) ? t("隐藏") : stored ? t("查看") : t("显示")}
  </button>
  {#if value || stored}
    <button type="button" class="quiet" disabled={busy} onclick={() => show(true)}>
      {copied ? t("已复制") : t("复制")}
    </button>
  {/if}
  {#if revealed}<bdi class="mono">{revealed}</bdi>{/if}
</div>

<style>
  .secret { display: flex; flex-wrap: wrap; align-items: end; gap: var(--inline-gap); }
  label { display: grid; flex: 1 1 12rem; min-width: 0; gap: var(--label-gap); color: var(--fg3); font-size: var(--text-caption); }
  input { min-width: 0; width: 100%; }
  bdi { flex-basis: 100%; user-select: all; white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
