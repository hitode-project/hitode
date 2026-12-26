<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { ISSUE_LABELS, PERF_ISSUES } from "../lib/report";
  import { SITUATIONS, type ReportForm } from "../lib/report-form.svelte";
  import Icon from "./Icon.svelte";

  let { form, detected }: { form: ReportForm; detected: boolean } = $props();
</script>

<div>
  {#if detected}
    <label class="detected">
      {t("问题类型")}
      <span class="select-face">
        <select bind:value={form.situation} disabled={form.sending}>
          {#each SITUATIONS as [key, label] (key)}
            <option value={key}>{t(label)}</option>
          {/each}
        </select>
        <Icon name="chevron-down" size={12} stroke={1.6} />
      </span>
    </label>
  {:else}
    <p id="report-symptom">{t("问题类型")}</p>
    <div class="tiles" role="radiogroup" aria-labelledby="report-symptom">
      {#each SITUATIONS as [key, label] (key)}
        <label class="tile" class:on={form.situation === key}>
          <input type="radio" name="sit" value={key} bind:group={form.situation} disabled={form.sending} />
          <span>{t(label)}</span>
        </label>
      {/each}
    </div>
  {/if}
  {#if form.isPerf}
    <div class="chips" role="group" aria-label={t("性能问题")}>
      {#each PERF_ISSUES as key (key)}
        <button class="chip" class:on={form.issues[key]} aria-pressed={form.issues[key] ?? false} disabled={form.sending} onclick={() => form.toggleIssue(key)}>
          {#if form.issues[key]}<Icon name="check" size={14} />{/if}
          <span>{t(ISSUE_LABELS[key])}</span>
        </button>
      {/each}
    </div>
  {/if}
</div>

<style>
  p { margin: 0 0 var(--inline-gap); font-size: var(--text-caption); color: var(--fg3); }
  .detected {
    display: flex;
    flex-wrap: wrap;
    gap: var(--label-gap) var(--form-gap);
    align-items: center;
    font-size: var(--text-body);
    color: var(--fg2);
  }
  /* Let the longest option move the picker onto its own line. */
  .select-face, select { flex: 1 1 auto; min-width: 0; }
  select {
    min-height: var(--control-height);
    padding-inline: var(--control-padding);
    border: none;
    border-radius: var(--radius-control);
    background: var(--control-fill);
    color: var(--fg);
    font: inherit;
    cursor: pointer;
  }
  .tiles { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--inline-gap); }
  @media (min-width: 600px) {
    .tiles { grid-template-columns: repeat(5, minmax(0, 1fr)); }
  }
  .chips { display: flex; flex-wrap: wrap; gap: var(--inline-gap); margin-top: var(--form-gap); }
  .chip { all: unset; }
  .tile, .chip {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: var(--label-gap);
    box-sizing: border-box;
    min-height: max(44px, var(--control-height));
    padding-inline: var(--inline-gap);
    border-radius: var(--radius-control);
    background: var(--field);
    color: var(--fg2);
    font-size: var(--text-body);
    text-align: center;
    text-wrap: balance;
    overflow-wrap: anywhere;
    cursor: pointer;
  }
  .chip { min-height: var(--control-height); padding-inline: var(--form-gap); border-radius: var(--radius-pill); }
  .tile input { position: absolute; opacity: 0; pointer-events: none; }
  .tile:hover, .chip:hover { background: var(--hover); color: var(--fg); }
  .on { background: var(--tint); color: var(--fg); font-weight: 500; box-shadow: inset 0 0 0 1.5px var(--accent); }
  .tile:focus-within, .chip:focus-visible, select:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
</style>
