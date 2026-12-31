<script lang="ts">
  import SelectFace from "./SelectFace.svelte";
  import { glossaryCard } from "../lib/anki";
  import { addCard, ankiError } from "../lib/dictionaries.svelte";
  import { entries, splitEntry } from "../lib/glossary";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { Vocabulary } from "../lib/translation";

  let { tables, source }: { tables: Vocabulary; source: string } = $props();
  const rows = $derived([...entries(tables).values()].map(({ row }) => splitEntry(row)).filter(item => item.translation));
  let selected = $state(0);
  let busy = $state(false);
  let status = $state("");

  async function add() {
    const row = rows[selected];
    if (busy || !row) return;
    busy = true;
    status = "";
    try {
      const added = await addCard(glossaryCard(row.original, row.translation, source), prefs.ankiDeck);
      status = added ? t("已添加") : t("Anki 里已有");
    } catch (reason) {
      status = ankiError(reason);
    } finally {
      busy = false;
    }
  }
</script>

{#if rows.length}
  <div class="picker">
    <SelectFace>
      <select aria-label={t("选择词条")} bind:value={selected} disabled={busy} onchange={() => status = ""}>
        {#each rows as row, index}
          <option value={index}>{row.original} → {row.translation}</option>
        {/each}
      </select>
    </SelectFace>
    <button class="secondary" disabled={busy} onclick={add}>{busy ? t("正在添加…") : t("加到 Anki")}</button>
  </div>
  {#if status}<p role="status">{status}</p>{/if}
{/if}

<style>
  .picker { display: flex; align-items: center; gap: var(--inline-gap); margin-top: var(--inline-gap); }
  .picker :global(.select-face) { flex: 1; }
  select { min-width: 0; flex: 1; background: var(--field); color: inherit; border: 0; padding: 8px; border-radius: 8px; }
  p { color: var(--fg2); font-size: var(--text-body); }
</style>
