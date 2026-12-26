<script lang="ts">
  import FeedbackMail from "./FeedbackMail.svelte";
  import Icon from "./Icon.svelte";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import { workKey, type Linked } from "../lib/metadata";
  import { FEEDBACK_HINT, ReportDelivery } from "../lib/report-form.svelte";
  import type { CrashEntry } from "../lib/failures.svelte";
  import type { ReceiptHistory } from "../lib/receipts.svelte";
  import { nav } from "../lib/nav.svelte";

  let { entry, game, history }: {
    entry: CrashEntry;
    game: Linked | undefined;
    history: ReceiptHistory;
  } = $props();
  const receipt = $derived(history.forCrash(entry));
  const report = $derived(entry.report);
  class QuickReport extends ReportDelivery {
    get report() { return report; }
  }
  const delivery = new QuickReport();
  const gpu = $derived(report.platform.graphics);
  let busy = $state(false);

  async function deliver(issue: boolean) {
    busy = true;
    delivery.deliveryError = "";
    try {
      if (issue) await delivery.openIssue();
      else if (await delivery.save() && device.touch) await delivery.share();
    } finally {
      busy = false;
    }
  }
  let mail: FeedbackMail;
</script>

<FeedbackMail bind:this={mail} />

<div class="diagnosis">
  <details>
    <summary>{t("技术详情")}</summary>
    <p>{report.platform.model} · {report.platform.os} {report.platform.os_major}<br />
      {gpu.name} · {gpu.driver} · {gpu.tier}</p>
    <pre class="mono">{delivery.raw}</pre>
    <button class="quiet" onclick={() => void delivery.copy()}>{t(delivery.copied ? "已复制" : "复制报告")}</button>
  </details>
  <p>
    {t("崩溃报告不含游戏名。请补充游戏全名、游戏版本和所用补丁。")}
    {#if !game || !workKey(game)}
      {t("没打补丁可写「无补丁」，不清楚版本可写「版本未知」。")}
    {/if}
  </p>
  <div class="links">
    <button class="secondary" disabled={busy} onclick={() => void deliver(false)}><Icon name="file" />{t("导出报告")}</button>
    <button class="secondary" disabled={busy} onclick={() => mail.open(delivery)}><Icon name="mail" />{t("邮件反馈")}</button>
    <button class="secondary" disabled={busy} onclick={() => void deliver(true)}><Icon name="exit" />GitHub Issue</button>
    {#if !history.loading && !history.failed && (!receipt || receipt.pending)}
      <button class="primary" disabled={busy} onclick={() => nav.go({ name: "report", gameId: entry.id, crash: entry })}>
        {receipt ? t("预览并重试") : t("预览并匿名提交")} <Icon name="chevron-right" size={14} />
      </button>
    {/if}
  </div>
  <p>{t(FEEDBACK_HINT)}</p>
  <div role="status">
    {#if delivery.savedPath}<p>{delivery.savedLocation}</p>{/if}
    {#if delivery.attachReport}<p>{t(delivery.copied ? "已复制报告内容，可直接粘贴到问题中或附上此文件" : "把文件附到问题中")}</p>{/if}
    {#if delivery.deliveryError}<p>{delivery.deliveryError}</p>{/if}
    {#if delivery.shareError}<p>{t("未能分享报告，请重试。")}</p>{/if}
  </div>
</div>

<style>
  .diagnosis { text-align: left; min-width: 0; overflow-wrap: anywhere; }
  details { border-block: 1px solid var(--line); font-size: 14px; }
  summary { cursor: pointer; padding: 15px 0; }
  pre { background: var(--field); padding: 12px; font-size: 12px; line-height: 1.5; max-height: 34vh; overflow: auto; border-radius: 10px; user-select: text; }
  p { margin: 6px 0; font-size: 12px; color: var(--fg2); line-height: 1.6; user-select: text; }
  .links { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; padding-top: 16px; }
  .links button {
    min-height: 44px;
    height: auto;
    flex: 1 1 auto;
    padding: var(--label-gap) var(--control-padding);
    border: 1px solid var(--line);
    text-align: center;
    text-wrap: balance;
    overflow-wrap: anywhere;
  }
  .links .primary { flex-basis: 100%; border: none; }
</style>
