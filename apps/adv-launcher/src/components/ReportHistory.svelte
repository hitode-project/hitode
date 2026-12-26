<script lang="ts">
  import Icon from "./Icon.svelte";
  import type { ReceiptHistory } from "../lib/receipts.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { SITUATIONS } from "../lib/report-form.svelte";
  import { textLang } from "../lib/text-lang";

  let { history }: { history: ReceiptHistory } = $props();
  let confirming = $state("");
  let busy = $state("");
  let error = $state("");

  async function withdraw(id: string) {
    if (busy) return;
    busy = id;
    error = "";
    try {
      await history.withdraw(id);
    } catch {
      error = t("撤回未确认，请稍后重试。");
    } finally {
      busy = "";
      confirming = "";
    }
  }
</script>

{#each history.reports as r (r.id)}
  {@const title = library.get(r.gameId)?.title ?? t("已移除的游戏")}
  {@const kind = SITUATIONS.find(([key]) => key === (r.issue ?? "ok"))?.[1]}
  <div class="receipt" role="group" aria-label={title}>
    <span class="details" class:expanded={confirming === r.id}>
      <span lang={textLang(title)} class="ellipsis">{title}</span>
      <small>{new Date(r.created).toLocaleString()} · <span class="symptom">{t(kind ?? "其他")}</span></small>
      {#if r.pending && !history.withdrawn[r.id]}<small>{t("提交结果未确认，仍可撤回")}</small>{/if}
    </span>
    {#if history.withdrawn[r.id]}
      <small class="done" role="status"><Icon name="check" />{t("已撤回")}</small>
    {:else if confirming === r.id}
      <div class="actions">
        <button class="quiet danger" disabled={!!busy} onclick={() => withdraw(r.id)}>{busy ? t("撤回中…") : t("确认撤回")}</button>
        <button class="quiet" disabled={!!busy} onclick={() => (confirming = "")}>{t("取消")}</button>
      </div>
    {:else}
      <button class="secondary" disabled={!!busy} aria-label={t("撤回 {0} 的报告", title)} onclick={() => (confirming = r.id)}>{t("撤回")}</button>
    {/if}
  </div>
{:else}
  {#if history.failed}
    <p role="alert">{t("无法读取提交记录。")} <button class="quiet" onclick={() => history.load()}>{t("重试")}</button></p>
  {:else}
    <p role="status">{history.loading ? t("加载中") : t("本机暂无匿名报告")}</p>
  {/if}
{/each}
{#if error}
  <p role="alert">{error}</p>
{/if}

<style>
  .receipt { display: flex; flex-wrap: wrap; align-items: center; gap: 4px 8px; padding: 10px 0; border-top: 1px solid var(--line); }
  .receipt:first-of-type { margin-top: 12px; }
  .receipt:last-of-type { padding-bottom: 0; }
  .details { min-width: 0; flex: 1; display: grid; gap: 3px; font-size: 15px; font-weight: 500; }
  .expanded { flex-basis: min(100%, 180px); }
  .symptom { display: inline-block; }
  .ellipsis { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  small, p { color: var(--fg2); font-size: 12px; font-weight: 400; line-height: 1.55; }
  p { font-size: 13px; margin: 12px 0 0; }
  .actions, .done { display: flex; align-items: center; margin-left: auto; gap: 6px; flex-wrap: wrap; }
  .danger { color: var(--danger); }
  button { box-sizing: border-box; min-height: 44px; }
  .secondary { padding-inline: 18px; }
</style>
