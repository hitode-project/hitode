<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { SOURCES, type Source } from "../lib/metadata";
  import { recommendations, spoilers, statuses, type Change, type Remote } from "../lib/play-records";

  let { pending, source, remote, minutes, confirm, cancel }: {
    pending: Change | "import"; source: Source; remote: Remote; minutes: number;
    confirm: () => void; cancel: () => void;
  } = $props();
  const label = $derived(SOURCES[source].name);
</script>

<div class="confirm" role="group" aria-label={t("确认提交")}>
  <strong>{pending === "import" ? t("从 {0} 导入记录？", label) : t("确认提交到 {0}？", label)}</strong>
  {#if pending === "import"}
    <p>{t("只替换平台上已填写的内容，保留本机时长和统计。")}</p>
  {:else if pending.kind === "rating"}
    <p>{pending.score / 10}/10 {pending.recommend ? " · " + t(recommendations[pending.recommend]) : ""} {pending.spoiler ? " · " + t(spoilers[pending.spoiler]) : ""}</p>
    {#if pending.comment !== undefined}<p class="text">{pending.comment || t("清空平台短评")}</p>{/if}
    {#if source === "nextmoe" || (source === "bangumi" && !remote.private)}<p>{t("本次评价将公开。")}</p>{/if}
  {:else if pending.kind === "notes"}
    <p class="text">{pending.notes || t("清空列表备注")}</p>
  {:else if pending.kind === "minutes"}
    <p>{t("累计 {0} 分钟", minutes)}</p>
  {:else if pending.kind === "dates"}
    <p>{pending.started || remote.started || "—"} → {pending.finished || remote.finished || "—"}</p>
  {:else}
    <p>{t(statuses[pending.status])}
      {#if source === "bangumi"} · {t((remote.private ?? pending.private) ? "仅自己可见" : "公开收藏")}{/if}
    </p>
  {/if}
  <div class="actions">
    <button class="secondary" onclick={cancel}>{t("取消")}</button>
    <button class="primary" onclick={confirm}>{t(pending === "import" ? "确认导入" : "确认提交")}</button>
  </div>
</div>

<style>
  .confirm { display: grid; gap: var(--inline-gap); padding: var(--form-gap); background: var(--control-fill); border: 1px solid var(--accent); border-radius: var(--radius-inset); }
  p { margin: 0; font-size: var(--text-body); line-height: 1.6; color: var(--fg2); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--inline-gap); }
  .text { white-space: pre-wrap; overflow-wrap: anywhere; max-height: 12em; overflow: auto; user-select: text; }
  .actions button { flex: 1 0 auto; }
  .actions .secondary { font-size: var(--text-body); padding-inline: var(--form-gap); }
</style>
