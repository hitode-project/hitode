<script lang="ts">
  import { untrack } from "svelte";
  import { dialogFocus } from "../lib/dialog-focus";
  import { locale, t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { SENT, SOURCES, SOURCE_PREF, sourceOrder, type Source } from "../lib/metadata";
  import { fillFromNextmoe, lacksNextmoe } from "../lib/metadata-link";
  import { nav } from "../lib/nav.svelte";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import Portal from "./Portal.svelte";
  import { pop, veil } from "../lib/transitions";

  /**
   * Asked once: which sources may be asked without a click. All are checked,
   * and nothing is sent before the player agrees. An earlier no to VNDB stays.
   */
  let { ondone }: { ondone?: () => void } = $props();
  const order = untrack(() => sourceOrder(prefs.sourceOrder, locale()));
  const chosen = $state<Record<Source, boolean>>({
    vndb: untrack(() => prefs.fetchVndb || !prefs.vndbAsked), nextmoe: true, bangumi: true,
  });
  const waiting = $derived(chosen.nextmoe ? library.games.filter(lacksNextmoe).length : 0);
  let answered = false;
  let dialog = $state<HTMLElement>();
  $effect(() => dialog?.focus({ preventScroll: true }));
  $effect(() => nav.onBack(() => { later(); return true; }, () => dialog));

  // Back can reach the guide once more while it leaves.
  function finish(): void {
    prefs.sourcesAsked = true;
    savePrefs();
    ondone?.();
  }
  function later(): void {
    if (answered) return;
    answered = true;
    finish();
  }
  function allow(): void {
    if (answered) return;
    answered = true;
    const fill = waiting > 0;
    for (const source of order) setPref(SOURCE_PREF[source], chosen[source]);
    finish();
    // Cover lookup in Settings offers the same again after a failure.
    if (fill) void fillFromNextmoe().catch(console.error);
  }
</script>

<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" transition:veil aria-label={t("关闭")} onclick={later}></button>
  <div
    class="dialog"
    transition:pop
    bind:this={dialog}
    role="dialog"
    aria-modal="true"
    aria-labelledby="metadata-guide-title"
    tabindex="-1"
    {@attach dialogFocus}
    onkeydown={(event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        later();
      }
    }}
  >
    <h2 id="metadata-guide-title">{t("自动获取简介和封面？")}</h2>
    <p>{t("Hitode 可以从这些网站查找作品资料，添加游戏时列出候选作品供你选择。")}</p>
    <ul>
      {#each order as source (source)}
        <li><label><span>{SOURCES[source].name}<small>{t(SOURCES[source].about)}</small></span><input type="checkbox" bind:checked={chosen[source]} /></label></li>
      {/each}
    </ul>
    {#if waiting}<p>{t("开启后会为已关联 VNDB 的 {0} 部游戏获取简介，只发送 VNDB 编号。", waiting)}</p>{/if}
    <p class="hint">{t(SENT)}</p>
    <p class="hint">{t("你可以随时在设置中更改。")}</p>
    <div class="actions">
      <button type="button" class="quiet" onclick={later}>{t("暂不开启")}</button>
      <button type="button" class="primary" disabled={!order.some((source) => chosen[source])} onclick={allow}>{t("开启")}</button>
    </div>
  </div>
</div>
</Portal>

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
  }
  .dialog {
    position: relative;
    background: var(--pop);
    color: var(--fg);
    padding: 22px 24px 20px;
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08);
    width: min(420px, calc(100vw - 32px));
    box-sizing: border-box;
    outline: none;
  }
  h2 {
    margin: 0 0 10px;
    font-size: 17px;
    line-height: 1.35;
    font-weight: 600;
  }
  p {
    margin: 0 0 8px;
    font-size: 13.5px;
    line-height: 1.6;
    color: var(--fg2);
  }
  ul { display: grid; gap: 6px; margin: 16px 0 14px; padding: 0; list-style: none; }
  label { display: flex; align-items: center; gap: 12px; padding: 10px 14px; border-radius: 12px; background: var(--field); font-size: 14px; cursor: pointer; }
  label span { flex: 1; min-width: 0; }
  input { flex: none; width: 18px; height: 18px; margin: 0; accent-color: var(--accent); }
  small { display: block; margin-top: 1px; font-size: 12px; line-height: 1.5; color: var(--fg3); }
  .hint { font-size: 12.5px; color: var(--fg3); }
  .actions {
    display: flex;
    justify-content: flex-end;
    align-items: center;
    gap: 8px;
    margin-top: 20px;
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
</style>
