<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import type { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import type { Cleanup } from "../lib/subtitles";
  import Icon from "./Icon.svelte";

  let { reader }: { reader: SubtitleReader } = $props();
  const selected = $derived(reader.selected);
  let code = $derived(reader.options.code ?? "");
  let editing = $state(false);
  const order = $derived([...new Set([...selected.filter(Boolean), ...reader.lines.keys()])]);
  const filters = $derived<{ key: Cleanup; label: string }[]>([
    { key: "repeats", label: t("去除重复") },
    { key: "ruby", label: t("去除注音") },
    { key: "controls", label: t("过滤控制符") },
  ]);

  function toggle(name: string) {
    reader.select(selected.includes(name) ? selected.filter(s => s !== name) : [...selected, name]);
  }

  function earlier(i: number) {
    const order = selected.slice();
    order.splice(i - 1, 0, ...order.splice(i, 1));
    reader.select(order);
  }
</script>

<div class="sources">
  <div class="top">
    <button class="quiet" aria-pressed={!selected.length} onclick={() => reader.select([])}>
      {#if !selected.length}<Icon name="check" />{/if}{t("自动选择")}
    </button>
    <button class="quiet" aria-expanded={editing} onclick={() => editing = !editing}>
      {t("文本处理与 H-Code")}<Icon name={editing ? "chevron-down" : "chevron-right"} size={14} />
    </button>
  </div>
  {#if editing}
    <div class="filters">
      {#each filters as filter}
        <button class="quiet" aria-pressed={reader.options.clean?.includes(filter.key) ?? false} onclick={() => reader.toggle(filter.key)}>
          {filter.label}
        </button>
      {/each}
    </div>
    <form onsubmit={e => { e.preventDefault(); void reader.setCode(code.trim()); }}>
      <label class="field input-wrap">
        <input aria-label="H-Code" placeholder={t("H-Code（可选）")} bind:value={code}
          autocapitalize="none" autocomplete="off" spellcheck="false" disabled={reader.busy} />
      </label>
      {#if reader.activeCode || reader.options.code}
        <button class="quiet" type="button" disabled={reader.busy} onclick={() => { code = ""; void reader.setCode(""); }}>{t("清除")}</button>
      {/if}
      <button class="secondary" disabled={reader.busy || !code.trim() || code.trim() === reader.activeCode}>{t("应用")}</button>
    </form>
  {/if}
  {#if reader.error}<p class="error" role="alert">{reader.error}</p>{/if}
  <p>{t("可多选，按顺序合并。")}</p>
  {#if selected.includes("")}<p>{t("已保存的来源尚未匹配，可重新选择。")}</p>{/if}
  {#each order as name (name)}
    {@const line = reader.lines.get(name)!}
    {@const index = selected.indexOf(name)}
    <div class="source" class:chosen={index >= 0}>
      <button class="pick quiet" aria-pressed={index >= 0} onclick={() => toggle(name)}>
        <span class="number">{index >= 0 ? index + 1 : ""}</span>
        <span>{name}</span>
        <span class="sample" lang="ja">{line.text}</span>
      </button>
      {#if index > 0}
        <button class="icon-btn" aria-label={t("上移 {0}", name)} onclick={() => earlier(index)}>
          <span style="transform:rotate(-90deg)"><Icon name="chevron-right" /></span>
        </button>
      {/if}
    </div>
  {/each}
</div>

<style>
  .sources { display: flex; flex-direction: column; min-width: 0; gap: 6px; }
  .top, .source, .filters, .pick, form { display: flex; align-items: center; gap: 6px; }
  .top { justify-content: space-between; flex-wrap: wrap; }
  p { color: var(--fg3); font-size: 12px; margin: 0; }
  button { min-height: 40px; box-sizing: border-box; }
  .source, .quiet { border-radius: 10px; }
  .chosen, .filters [aria-pressed="true"] { background: color-mix(in srgb, var(--accent) 12%, transparent); }
  .quiet[aria-expanded="true"], .quiet[aria-pressed="true"] { color: var(--accent); }
  .pick { flex: 1; min-width: 0; gap: 8px; padding-inline: 8px; }
  .number { flex: none; width: 18px; height: 18px; text-align: center; line-height: 18px;
    border: 1px solid var(--line); border-radius: 6px; font-size: 12px; }
  .chosen .number { background: var(--accent); color: var(--on-accent); border-color: var(--accent); }
  .pick span:not(.number) { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .sample { flex: 1; color: var(--fg2); }
  .icon-btn { width: 42px; }
  .filters { flex-wrap: wrap; gap: 2px; border-top: 1px solid var(--line); padding-top: 6px; }
  .filters button { font-size: 12px; padding-inline: 8px; }
  form label { min-width: 0; flex: 1; }
  form button { flex: none; }
  .error { color: var(--danger); overflow-wrap: anywhere; }
</style>
