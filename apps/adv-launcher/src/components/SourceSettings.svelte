<script lang="ts">
  import { tick } from "svelte";
  import { flip } from "svelte/animate";
  import { locale, t } from "../lib/i18n.svelte";
  import { SOURCES, SOURCE_PREF, sourceOrder, type Source } from "../lib/metadata";
  import { prefs } from "../lib/prefs.svelte";
  import { motionMs } from "../lib/reduced-motion";
  import { setPref } from "../lib/settings-form.svelte";
  import Icon from "./Icon.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let { touch = false }: { touch?: boolean } = $props();
  const order = $derived(sourceOrder(prefs.sourceOrder, locale()));
  let list = $state<HTMLElement>();

  async function raise(source: Source): Promise<void> {
    const at = order.indexOf(source);
    if (at < 1) return;
    const next = [...order];
    next.splice(at, 1);
    next.splice(at - 1, 0, source);
    setPref("sourceOrder", next);
    await tick();
    // The row moved in the page, which drops the focus; the first has no way up.
    const row = list?.querySelector(`[data-source="${source}"]`);
    row?.querySelector<HTMLElement>("button:not(:disabled)")?.focus({ preventScroll: true });
  }
</script>

<div class="sources" role="group" aria-labelledby="source-title">
  <div class="head">
    <span class="title"><span id="source-title">{t("自动获取资料")}</span><small>{t("同一种语言的简介，优先用排在前面的来源。")}</small></span>
    {#if prefs.sourceOrder}
      <button class="quiet" onclick={() => setPref("sourceOrder", null)}>{t("恢复默认顺序")}</button>
    {/if}
  </div>
  <ol bind:this={list}>
    {#each order as source, i (source)}
      {@const { name, about } = SOURCES[source]}
      <li data-source={source} animate:flip={{ duration: motionMs("medium") }}>
        <button class="up" class:touch disabled={i === 0} aria-label={t("提高 {0} 的优先级", name)} title={t("提高优先级")} onclick={() => void raise(source)}>
          <Icon name="chevron-up" size={14} />
        </button>
        <span class="title"><span>{name}</span><small>{t(about)}</small></span>
        <SettingsSwitch {touch} label={t("自动从 {0} 获取资料", name)} checked={prefs[SOURCE_PREF[source]]} onchange={(v) => setPref(SOURCE_PREF[source], v)} />
      </li>
    {/each}
  </ol>
</div>

<style>
  .sources { padding: 14px 0 6px; border-bottom: 1px solid var(--line); }
  .head, li { display: flex; align-items: center; gap: 12px; }
  .title { flex: 1; min-width: 0; font-size: 14px; }
  small { display: block; margin-top: 2px; font-size: 12px; line-height: 1.5; color: var(--fg3); }
  ol { margin: 6px 0 0; padding: 0; list-style: none; }
  li { min-height: 56px; }
  .up {
    all: unset;
    box-sizing: border-box;
    flex: none;
    display: grid;
    place-items: center;
    width: 32px;
    height: 32px;
    border-radius: 50%;
    background: var(--field);
    color: var(--fg2);
    cursor: pointer;
    transition: opacity var(--motion-fast) ease, color var(--motion-fast) ease;
  }
  .up.touch { width: 40px; height: 40px; }
  .up:hover { color: var(--accent); }
  .up:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .up:disabled { opacity: 0; cursor: default; }
  .quiet { flex: none; }
</style>
