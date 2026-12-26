<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import type { ReportForm } from "../lib/report-form.svelte";
  import Icon from "./Icon.svelte";

  let { form }: { form: ReportForm } = $props();
</script>

<div class="list">
  {#each form.rows as row (row.id)}
    {@const key = row.optional}
    <div class="rw" class:off={row.removed}>
      <span class="k">{row.label}</span>
      {#if key === "title"}
        <label class="v txt">
          <input type="checkbox" checked={!form.off.title} onchange={(event) => (form.off.title = !event.currentTarget.checked)} />
          <span>{row.value}</span>
        </label>
      {:else}
        <span class="v" class:mono={!row.txt} class:txt={row.txt}>{row.value}</span>
      {/if}
      {#if row.locked}
        <span class="lock" role="img" aria-label={t("{0}：必需，无法移除", row.label)}>
          <Icon name="lock" size={14} />
        </span>
      {:else if key}
        {#if row.removed}
          <button class="addback" aria-label={t("加回{0}", row.label)} onclick={() => (form.off[key] = false)}>{t("加回")}</button>
        {:else}
          <button class="act" aria-label={t("不发送{0}", row.label)} onclick={() => (form.off[key] = true)}>
            <Icon name="close" size={14} stroke={1.6} />
          </button>
        {/if}
      {/if}
    </div>
  {/each}
</div>

<style>
  .list {
    container-type: inline-size;
    border-top: 1px solid var(--line);
  }
  .rw {
    display: grid;
    grid-template-columns: min(8em, 27%) minmax(0, 1fr) auto;
    align-items: center;
    column-gap: var(--inline-gap);
    min-height: calc(var(--control-height) + var(--label-gap));
    border-bottom: 1px solid var(--line);
    font-size: var(--text-body);
    line-height: 1.45;
    overflow-wrap: anywhere;
  }
  .k { color: var(--fg2); text-wrap: balance; }
  .v {
    min-width: 0;
    padding-block: var(--label-gap);
    font-size: var(--text-caption);
    color: var(--fg);
    word-break: normal;
    white-space: pre-wrap;
  }
  .txt { font-size: var(--text-body); }
  label { display: flex; gap: var(--label-gap); align-items: baseline; }
  input { flex: none; margin: 0; accent-color: var(--accent-fill); }
  .off .k, .off .v { color: var(--fg3); }
  .off .v { text-decoration: line-through; }
  button { all: unset; cursor: pointer; border-radius: var(--radius-pill); }
  .lock, button {
    box-sizing: border-box;
    min-width: var(--control-height);
    min-height: var(--control-height);
    display: grid;
    place-items: center;
    color: var(--fg3);
  }
  .addback { padding-inline: var(--inline-gap); font-size: var(--text-caption); color: var(--accent); }
  button:hover { background: var(--hover); }
  .act:hover { color: var(--fg); }
  button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  :global(:root[data-device="phone"]) :is(.lock, button) { min-width: 44px; min-height: 44px; }
  :global(:root[data-device="phone"]) :is(.txt, .addback) { font-size: var(--text-lead); }

  /* Leave the full value readable next to the action in narrow windows. */
  @container (max-width: 21rem) {
    .rw {
      grid-template-columns: minmax(0, 1fr) auto;
      padding-block: var(--inline-gap);
    }
    .k { font-size: var(--text-caption); }
    .v { grid-column: 1; padding-block: 0; }
    .lock, button { grid-column: 2; grid-row: 1 / 3; }
  }
</style>
