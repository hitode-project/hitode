<script lang="ts">
  import Icon from "./Icon.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { Source } from "../lib/metadata";
  import { recommendations, spoilers, statuses, type Draft, type Remote } from "../lib/play-records";

  let { draft = $bindable(), source, remote, disabled }: {
    draft: Draft; source: Source; remote: Remote | null; disabled: boolean;
  } = $props();
</script>

<fieldset {disabled}>
  <div class="grid">
    <label>{t("游玩状态")}
      <span class="select-face">
        <select bind:value={draft.status}>
          <option value="">{t("未设置")}</option>
          {#each Object.entries(statuses) as [key, name]}<option value={key}>{t(name)}</option>{/each}
        </select>
        <Icon name="chevron-down" size={12} stroke={1.6} />
      </span>
    </label>
    <label>{t("评分（1–10）")}
      <input type="number" min="1" max="10" step="0.1" placeholder="—" bind:value={draft.score} />
    </label>
  </div>
  <label>{t("我的短评")}
    <textarea rows="3" bind:value={draft.comment} placeholder={t("写下你的游戏体验…")}></textarea>
  </label>
  {#if source === "nextmoe"}
    <div class="grid">
      <label>{t("推荐度")}
        <span class="select-face">
          <select bind:value={draft.recommend}>
            <option value="">{remote?.recommend ? t(recommendations[remote.recommend]) : t("请选择")}</option>
            {#each Object.entries(recommendations) as [key, name]}<option value={key}>{t(name)}</option>{/each}
          </select>
          <Icon name="chevron-down" size={12} stroke={1.6} />
        </span>
      </label>
      <label>{t("剧透程度")}
        <span class="select-face">
          <select bind:value={draft.spoiler}>
            {#each Object.entries(spoilers) as [key, name]}<option value={key}>{t(name)}</option>{/each}
          </select>
          <Icon name="chevron-down" size={12} stroke={1.6} />
        </span>
      </label>
    </div>
  {:else if source === "vndb"}
    <div class="grid">
      <label>{t("开始日期")}<input type="date" bind:value={draft.started} /></label>
      <label>{t("完成日期")}<input type="date" bind:value={draft.finished} /></label>
    </div>
    <label>{t("VNDB 列表备注")}<textarea rows="2" bind:value={draft.notes}></textarea></label>
  {/if}
</fieldset>

<style>
  fieldset { display: grid; gap: var(--form-gap); min-width: 0; border: 0; padding: 0; margin: 0; }
  /* Size each pair by its longest option, including choices that are not selected yet. */
  .grid { display: flex; flex-wrap: wrap; gap: var(--form-gap); }
  .grid label { flex: 1 1 auto; max-width: 100%; }
  label { display: grid; gap: var(--label-gap); min-width: 0; }
  select, textarea, input { min-width: 0; width: 100%; min-height: var(--control-height); box-sizing: border-box; font-size: var(--input-size); padding: var(--control-padding); border-radius: var(--radius-control); border: 1px solid var(--line); background: var(--control-fill); }
  input, select { padding-block: var(--label-gap); }
  :is(input, select, textarea):focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  option { color: var(--fg); background: var(--panel); }
  textarea { resize: vertical; line-height: 1.5; user-select: text; }
</style>
