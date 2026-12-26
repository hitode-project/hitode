<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import type { ReportForm } from "../lib/report-form.svelte";
  import FeedbackMail from "./FeedbackMail.svelte";
  import Icon from "./Icon.svelte";

  let { form }: { form: ReportForm } = $props();
  let mail: FeedbackMail;
</script>

<FeedbackMail bind:this={mail} />

<div class="details">
  {#if form.context?.title && !form.off.title}
    <label>
      {t("补丁名称和版本")}
      <input placeholder={t("如「某组汉化 v1.2」")} maxlength="80" bind:value={form.edition} />
    </label>
  {:else if form.reportHint}
    <p id="report-hint">{form.reportHint}</p>
  {/if}
  <textarea
    rows="2"
    aria-label={t("补充说明（可选）")}
    aria-describedby={form.reportHint ? "report-hint" : undefined}
    placeholder={t("补充说明（可选）")}
    bind:value={form.note}
    maxlength="2000"
  ></textarea>
  <div class="channels">
    <button onclick={() => mail.open(form.report)} disabled={form.sending || form.recovering}>
      <Icon name="mail" size={16} />{t("邮件反馈")}<small>{t("私下沟通")}</small>
    </button>
    <button onclick={() => form.openIssue()} disabled={form.sending || form.recovering}>
      GitHub Issue <Icon name="exit" size={14} /><small>{t("公开")}</small>
    </button>
  </div>
  <small>{t("详细反馈可附报告文件或脱敏日志。")}</small>
</div>

<style>
  .details {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 8px;
    font-size: 13px;
    line-height: 1.5;
    color: var(--fg2);
  }
  p { margin: 0; }
  label {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  input, textarea {
    box-sizing: border-box;
    min-width: 0;
    padding: 9px 12px;
    border: 0;
    border-radius: 10px;
    background: var(--field);
    font: inherit;
    color: var(--fg);
  }
  input { flex: 1; }
  textarea { resize: none; }
  input::placeholder, textarea::placeholder { color: var(--fg3); }
  .channels { display: flex; flex-wrap: wrap; gap: 6px 18px; }
  button {
    all: unset; display: inline-flex; align-items: center; gap: 5px; min-height: 32px;
    color: var(--accent); font-weight: 500; cursor: pointer; border-radius: 6px;
  }
  button:hover { text-decoration: underline; }
  small { color: var(--fg2); font-size: 12px; font-weight: 400; }
  input:focus-visible, textarea:focus-visible, button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  :global(:root[data-device="phone"]) :is(input, textarea) {
    min-height: 44px;
    font-size: 15px;
    border-radius: 12px;
  }
  :global(:root[data-device="phone"]) button {
    min-height: 44px;
    font-size: 14px;
  }
</style>
