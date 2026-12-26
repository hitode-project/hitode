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
  import SourceAccount from "./SourceAccount.svelte";

  let { touch = false, standalone = false }: { touch?: boolean; standalone?: boolean } = $props();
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
    <span class="title" id="source-title">{t(standalone ? "来源优先级" : "资料源与账号")}</span>
    {#if prefs.sourceOrder}
      <button class="quiet" onclick={() => setPref("sourceOrder", null)}>{t("恢复默认顺序")}</button>
    {/if}
  </div>
  <small>{t("自动获取资料时，Hitode 会向已开启的来源发送游戏名、作品标题或 ID。绑定账号不会开启自动获取。")}</small>
  <div class="head captions">
    <small>{t("靠前的来源优先")}</small>
    <small>{t("自动获取资料")}</small>
  </div>
  <ol bind:this={list}>
    {#each order as source, i (source)}
      {@const { name, about } = SOURCES[source]}
      <li data-source={source} animate:flip={{ duration: motionMs("medium") }}>
        <button class="up" disabled={i === 0} aria-label={t("提高 {0} 的优先级", name)} title={t("提高优先级")} onclick={() => void raise(source)}>
          <Icon name="chevron-up" size={14} />
        </button>
        <span class="title" id={"source-" + source}><span>{name}</span><small>{t(about)}</small></span>
        <SettingsSwitch {touch} label={t("自动从 {0} 获取资料", name)} checked={prefs[SOURCE_PREF[source]]} onchange={(v) => setPref(SOURCE_PREF[source], v)} />
        <div class="binding"><SourceAccount {source} /></div>
      </li>
    {/each}
  </ol>
</div>

<style>
  .sources { padding: var(--form-gap) 0 var(--label-gap); border-bottom: 1px solid var(--line); }
  .head { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: var(--nav-inset) var(--form-gap); }
  .captions { margin-top: 10px; }
  .captions small:last-child { margin-left: auto; }
  .title { flex: 1; min-width: 0; font-size: var(--text-lead); }
  small { display: block; margin-top: 2px; font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); }
  ol { margin: 0; padding: 0; list-style: none; }
  li { display: grid; align-items: center; grid-template-columns: auto minmax(0, 1fr) auto; gap: var(--nav-inset) var(--form-gap); padding: var(--control-padding) 0; }
  li + li { border-top: 1px solid var(--line); }
  .binding { grid-column: 2 / -1; min-width: 0; }
  .up {
    all: unset;
    box-sizing: border-box;
    flex: none;
    display: grid;
    place-items: center;
    width: var(--control-height);
    height: var(--control-height);
    border-radius: 50%;
    background: var(--field);
    color: var(--fg2);
    cursor: pointer;
    transition: opacity var(--motion-fast) ease, color var(--motion-fast) ease;
  }
  .up:hover { color: var(--accent); }
  .up:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .up:disabled { opacity: 0; cursor: default; }
  .quiet { flex: none; }
</style>
