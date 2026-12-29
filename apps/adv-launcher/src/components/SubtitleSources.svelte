<script lang="ts">
  import { expand } from "../lib/transitions";
  import { t } from "../lib/i18n.svelte";
  import type { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import { originalLang, type Cleanup } from "../lib/subtitles";
  import Icon from "./Icon.svelte";

  let { reader, selected, onselect, needsConfirmation, ontrial }: {
    reader: SubtitleReader;
    selected: string[];
    ontrial: () => void;
    onselect: (names?: string[]) => void;
    needsConfirmation: boolean;
  } = $props();
  let code = $derived(reader.options.code ?? "");
  let editing = $state(false);
  let delay = $derived(reader.options.delayMs ?? 500);
  const order = $derived([...new Set([
    ...reader.selected, reader.preferred, ...reader.candidates, ...reader.lines.keys(),
  ])].filter(name => reader.lines.has(name)));
  const filters = $derived<{ key: Cleanup; label: string }[]>([
    { key: "repeats", label: t("去除重复") },
    { key: "ruby", label: t("去除注音") },
    { key: "controls", label: t("过滤控制符") },
  ]);

  function toggle(name: string) {
    onselect(selected.includes(name) ? selected.filter(s => s !== name) : [...selected, name]);
  }

  function earlier(i: number) {
    const order = selected.slice();
    order.splice(i - 1, 0, ...order.splice(i, 1));
    onselect(order);
  }
</script>

<div class="sources">
  <div class="top">
    {#if needsConfirmation}
      <p class="prompt">{t("已预选推荐来源，可调整后确认。")}</p>
    {:else}
      <button class="quiet" aria-pressed={!selected.length} onclick={() => onselect()}>
        {#if !selected.length}<Icon name="check" />{/if}{t("自动选择")}
      </button>
    {/if}
    <button class="quiet" aria-expanded={editing} onclick={() => editing = !editing}>
      H-Code<Icon name={editing ? "chevron-down" : "chevron-right"} size={14} />
    </button>
  </div>
  {#if editing}
    <form transition:expand onsubmit={e => { e.preventDefault(); void reader.setCode(code.trim()); }}>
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
  <label class="delay">
    {t("拼接等待")}
    <input type="range" min="50" max="1500" step="50" bind:value={delay}
      aria-label={t("拼接等待")} aria-valuetext="{delay} ms"
      onchange={event => reader.setDelay(event.currentTarget.valueAsNumber)} />
    <span>{delay} ms</span>
  </label>
  <div class="filters">
    {#each filters as filter}
      {@const active = reader.filters.includes(filter.key)}
      <button class="quiet" aria-pressed={active} onclick={() => reader.toggle(filter.key)}>
        {#if active}<Icon name="check" size={14} />{/if}{filter.label}
      </button>
    {/each}
  </div>
  {#if reader.error}<p class="error" role="alert">{reader.error}</p>{/if}
  {#if order.length > 1}
    <p>{t("角色名与台词分开时，先选角色名，再选台词即可合并。")}</p>
  {/if}
  <button class="quiet" onclick={ontrial}>{t("试读下一句")}<Icon name="chevron-right" size={14} /></button>
  {#if reader.selected.includes("")}<p>{t("已保存的来源尚未匹配，可重新选择。")}</p>{/if}
  {#each order as name (name)}
    {@const line = reader.lines.get(name)!}
    {@const index = selected.indexOf(name)}
    <div class="source" class:chosen={index >= 0}>
      <button class="pick quiet" aria-pressed={index >= 0} onclick={() => toggle(name)}>
        <span class="number">{index >= 0 ? index + 1 : ""}</span>
        <span class="name">{name}</span>
        <span class="sample" lang={originalLang(line.text)}>{line.text}</span>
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
  .top button, .sources > button.quiet { display: flex; align-items: center; gap: 4px; }
  p { color: var(--fg3); font-size: 12px; margin: 0; }
  button { min-height: 40px; box-sizing: border-box; }
  .source, .quiet { border-radius: 10px; }
  .chosen, .filters [aria-pressed="true"] { background: color-mix(in srgb, var(--accent) 12%, transparent); }
  :global([data-menu="cards"]) .source { border-radius: 16px; }
  :global([data-menu="cards"]) .chosen { background: var(--control-fill); }
  .quiet[aria-expanded="true"], .quiet[aria-pressed="true"] { color: var(--accent); }
  .prompt { flex: 1 1 115px; color: var(--fg2); line-height: 1.45; }
  .pick { display: grid; grid-template-columns: 18px minmax(0, 1fr); flex: 1; min-width: 0;
    gap: 2px 10px; padding: 6px 8px; text-align: left; min-height: 50px; }
  .pick .number { grid-row: 1 / 3; }
  .name { grid-row: 2; grid-column: 2; font-size: 11px; color: var(--fg3); }
  .sample { grid-row: 1; grid-column: 2; font-size: 14px; color: var(--fg); }
  .number { flex: none; width: 18px; height: 18px; text-align: center; line-height: 18px;
    border: 1px solid var(--line); border-radius: 6px; font-size: 12px; }
  .chosen .number { background: var(--accent-fill); color: var(--on-accent); border-color: var(--accent-fill); }
  .pick span:not(.number) { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .icon-btn { width: 42px; }
  .delay { display: grid; grid-template-columns: auto minmax(60px, 1fr) auto; align-items: center; gap: 10px; font-size: 13px; }
  .delay input { width: 100%; height: 36px; margin: 0; accent-color: var(--accent); cursor: pointer; }
  .delay span { min-width: 7ch; text-align: right; font-variant-numeric: tabular-nums; }
  .filters { flex-wrap: wrap; gap: 4px; }
  .filters button { display: flex; flex: 1; align-items: center; justify-content: center; gap: 3px;
    border: 1px solid var(--line); font-size: 12px; padding-inline: 5px; }
  form label { min-width: 0; flex: 1; }
  form button { flex: none; }
  .error { color: var(--danger); overflow-wrap: anywhere; }
</style>
