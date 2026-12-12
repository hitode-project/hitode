<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import FontOptions from "./FontOptions.svelte";
  import Icon from "./Icon.svelte";

  /** A game's own family replacements, shared by both settings screens. */
  let { form }: { form: GameForm } = $props();
  const id = $props.id();
  const replacements = $derived(Object.entries(form.setup.fontMap ?? {}));
  let family = $state("");
  let target = $state("");

  function add(): void {
    form.addReplacement(family, target.slice(5));
    family = "";
    target = "";
  }
</script>

<div class="row">
  <span class="t" id="{id}-own">{t("其他字体替换")}</span>
</div>
{#each replacements as [requested, chosen] (requested)}
  <div class="row sm">
    <span class="name ellipsis">{requested}</span>
    <span class="arrow" aria-hidden="true"><Icon name="chevron-right" size={12} stroke={1.6} /></span>
    <span class="val ellipsis" style="flex: 1">{chosen}</span>
    <button class="quiet end" aria-label={t("移除 {0}", requested)} onclick={() => form.removeReplacement(requested)}>{t("移除")}</button>
  </div>
{/each}
<div class="row sm" role="group" aria-labelledby="{id}-own">
  <div class="field">
    <input type="text" bind:value={family} placeholder={t("游戏使用的字体名")} aria-label={t("游戏使用的字体名")}
      autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false} />
  </div>
  <span class="arrow" aria-hidden="true"><Icon name="chevron-right" size={12} stroke={1.6} /></span>
  <label class="field pick">
    <span class="ellipsis">{target ? target.slice(5) : t("替换为…")}</span>
    <select bind:value={target} aria-label={t("替换为")}>
      <option value="" disabled>{t("替换为…")}</option>
      <FontOptions {form} value={target} />
    </select>
  </label>
  <button class="quiet end" disabled={!family.trim() || !target} onclick={add}>{t("添加")}</button>
</div>

<style>
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 52px;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
  }
  .row.sm {
    min-height: 44px;
    gap: 10px;
  }
  .t {
    flex: 1 1 auto;
    min-width: 0;
  }
  .val {
    min-width: 0;
    font-size: 12px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .row.sm .val {
    flex: 1 1 0;
  }
  .name {
    flex: 0 1 auto;
    max-width: 50%;
    font-family: var(--font-mono);
    font-size: 13px;
  }
  .arrow {
    display: flex;
    flex: 0 0 auto;
    color: var(--fg3);
  }
  .field {
    flex: 1 1 0;
    min-width: 0;
  }
  .pick {
    position: relative;
    color: var(--fg);
    font-size: 13px;
    cursor: pointer;
  }
  .pick select {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    opacity: 0;
    cursor: pointer;
  }
  .end {
    margin-right: -10px;
  }
  .quiet:disabled {
    opacity: 0.4;
    cursor: default;
  }
</style>
