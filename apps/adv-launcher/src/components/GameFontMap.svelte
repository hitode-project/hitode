<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import FontOptions from "./FontOptions.svelte";
  import Icon from "./Icon.svelte";

  /** The families the game lacked at its last run, each with a replacement menu; shared by both settings screens. */
  let { form }: { form: GameForm } = $props();
  const replaced = $derived(form.missingFonts.filter((missing) => missing.target).length);
</script>

{#if form.missingFonts.length > 0}
  <!-- Collapsed: a game can lack many families. -->
  <details>
    <summary>
      <span class="t">{t("缺少的字体")}</span>
      <span class="val">{t("{0} 个 · 已替换 {1} 个", form.missingFonts.length, replaced)}</span>
      <span class="chev" aria-hidden="true"><Icon name="chevron-down" size={12} stroke={1.6} /></span>
    </summary>
    <p class="hint">{t("游戏上次运行时没有找到")}</p>
    {#each form.missingFonts as missing (missing.family)}
      {@const value = missing.target ? `font:${missing.target}` : "auto"}
      <div class="row sm">
        <span class="name ellipsis" title={missing.family}>{missing.family}</span>
        <span class="arrow" aria-hidden="true"><Icon name="chevron-right" size={12} stroke={1.6} /></span>
        <label class="field pick">
          <span class="ellipsis">{missing.target ?? t("自动")}</span>
          <Icon name="chevron-down" size={12} stroke={1.6} />
          <select aria-label={t("{0} 的替换字体", missing.family)} onchange={(e) => form.replaceFont(missing.family, e.currentTarget.value)}>
            <option value="auto" selected={value === "auto"}>{t("自动")}</option>
            <FontOptions {form} {value} />
          </select>
        </label>
      </div>
    {/each}
  </details>
{/if}

<style>
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  details {
    border-bottom: 1px solid var(--line);
  }
  summary {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: var(--row-height);
    font-size: var(--row-size);
    cursor: pointer;
    list-style: none;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  .chev {
    display: flex;
    color: var(--fg3);
  }
  details[open] .chev {
    transform: rotate(180deg);
  }
  .hint {
    margin: 0 0 6px;
    font-size: 12px;
    color: var(--fg3);
  }
  details .row:last-child {
    border-bottom: none;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: var(--row-height);
    border-bottom: 1px solid var(--line);
    font-size: var(--row-size);
  }
  .row.sm {
    min-height: var(--row-height-sm);
    gap: 10px;
  }
  .t {
    flex: 1 1 auto;
    min-width: 0;
  }
  .val {
    font-size: 12px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .name {
    flex: 1 1 0;
    min-width: 0;
    font-size: 13px;
  }
  .arrow {
    display: flex;
    flex: 0 0 auto;
    color: var(--fg3);
  }
  .pick {
    position: relative;
    flex: 0 1 auto;
    min-width: 156px;
    max-width: 240px;
    justify-content: space-between;
    color: var(--fg);
    font-size: 13px;
    cursor: pointer;
  }
  .pick :global(svg) {
    flex: 0 0 auto;
    pointer-events: none;
    color: var(--fg3);
  }
  .pick select {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    opacity: 0;
    cursor: pointer;
  }
</style>
