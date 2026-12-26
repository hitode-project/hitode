<script lang="ts">
  import { on } from "svelte/events";
  import { inTauri, invokeHost } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { emailDraft, FEEDBACK_ADDRESS, type Report } from "../lib/report";
  import { copyText, ReportDelivery, SITUATIONS } from "../lib/report-form.svelte";
  import Icon from "./Icon.svelte";

  // Saving an optional attachment must leave the report screen and receipts intact.
  class Attachment extends ReportDelivery {
    readonly report: Report;
    constructor(report: Report) { super(); this.report = report; }
  }
  let dialog: HTMLDialogElement;
  let attachment = $state<Attachment>();
  let subject = $state("");
  let body = $state("");
  let copied = $state("");
  let error = $state("");
  let busy = $state(false);
  let visible = $state(false);
  $effect(() => {
    if (!visible) return;
    const back = nav.onBack(() => { dialog.close(); return true; });
    // Export can disable the focused button, leaving Escape targeted at the window.
    const key = on(window, "keydown", (event) => {
      if (event.key !== "Escape" || event.isComposing || !dialog.open) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      dialog.close();
    }, { capture: true });
    return () => { back(); key(); };
  });

  export function open(delivery: ReportDelivery) {
    const { report, message } = delivery;
    if (!report) return;
    if (attachment?.report !== report) {
      attachment = new Attachment(report);
      const symptoms = report.issues.map((key) => t(SITUATIONS.find(([id]) => id === key)?.[1] ?? "其他"));
      ({ subject, body } = emailDraft(report, symptoms.join(" / ") || t("能正常玩"), t, message));
    }
    copied = error = "";
    visible = true;
    dialog.showModal();
  }

  async function copy(field: string, text: string) {
    error = copied = "";
    if (await copyText(text, dialog)) copied = field;
    else error = t("无法写入剪贴板，请手动复制");
  }

  async function save(share: boolean) {
    if (!attachment || busy) return;
    busy = true;
    error = "";
    try {
      if (!attachment.savedPath && !(await attachment.save())) error = attachment.deliveryError;
      else if (share) {
        await attachment.share();
        if (attachment.shareError) error = t("未能分享报告，请重试。");
      }
    } finally {
      busy = false;
    }
  }

  async function compose() {
    error = "";
    try {
      if (!inTauri) throw "preview";
      await invokeHost("open_feedback_email", { subject, body });
    } catch (reason) {
      error = reason === "long" ? t("邮件过长，请复制到邮件应用中发送。") : t("无法打开邮件应用，请手动复制。");
    }
  }
</script>

{#snippet copyButton(label: string, text: string)}
  <button class="quiet" aria-label={t("复制{0}", label)} onclick={() => copy(label, text)}>
    {copied === label ? t("已复制") : t("复制")}
  </button>
{/snippet}

<dialog class="soft" bind:this={dialog} aria-label={t("邮件反馈")}
  onclose={() => visible = false}>
  <header>
    <h2>{t("邮件反馈")}</h2>
    <button class="quiet" aria-label={t("关闭")} onclick={() => dialog.close()}><Icon name="close" /></button>
  </header>
  <p>{t("邮件不公开。维护者能看到你的发件邮箱并回复。发送后无法在这里撤回。")}</p>
  <div class="fields" oninput={() => copied = error = ""}>
    <div class="row">
      <span>{t("收件人")}</span>
      <strong>{FEEDBACK_ADDRESS}</strong>
      {@render copyButton(t("收件人"), FEEDBACK_ADDRESS)}
    </div>
    <div class="row">
      <span>{t("邮件主题")}</span>
      {@render copyButton(t("邮件主题"), subject)}
    </div>
    <textarea
      class="subject"
      rows="2"
      aria-label={t("邮件主题")}
      bind:value={() => subject, (value) => subject = value.replace(/[\t\r\n]+/g, " ")}
    ></textarea>
    <div class="row">
      <span>{t("正文")}</span>
      {@render copyButton(t("正文"), body)}
    </div>
    <textarea rows="9" aria-label={t("正文")} bind:value={body}></textarea>
  </div>
  <p>{t("发送前，可在邮件应用中附上截图、诊断报告或脱敏日志。请勿发送游戏文件。")}</p>
  <div role="status">
    {#if attachment?.savedPath}<p class="path">{attachment.savedLocation}</p>{/if}
    {#if error}<p class="error">{error}</p>{/if}
  </div>
  <footer>
    <button class="secondary" disabled={busy || !!attachment?.savedPath} onclick={() => save(false)}>
      <Icon name="file" />{attachment?.savedPath ? t("已保存") : t("导出报告")}
    </button>
    {#if device.touch}
      <button class="secondary" disabled={busy} onclick={() => save(true)}>{t("分享报告")}</button>
    {/if}
    <button class="primary" disabled={busy} onclick={compose}>{t("打开邮件应用")}<Icon name="exit" size={14} /></button>
  </footer>
</dialog>

<style>
  dialog {
    box-sizing: border-box; color: var(--fg); background: var(--pop); border: 1px solid var(--line);
    border-radius: 18px; padding: clamp(14px, 4vw, 22px); width: min(510px, calc(100% - 24px));
    max-height: calc(100% - 32px - env(safe-area-inset-top) - env(safe-area-inset-bottom));
    overflow: auto; overscroll-behavior: contain; text-align: left; font-size: 14px;
  }
  dialog::backdrop { background: rgb(0 0 0 / 46%); }
  header, .row, footer { display: flex; align-items: center; gap: 8px; }
  header, .row { justify-content: space-between; }
  h2 { font-size: 18px; margin: 0; }
  p { font-size: 13px; line-height: 1.5; margin: 4px 0 10px; color: var(--fg2); }
  .fields { margin-bottom: 10px; }
  .row { min-height: 42px; }
  .row + .row { border-top: 1px solid var(--line); }
  span { font-size: 13px; color: var(--fg2); }
  strong { flex: 1; font-weight: 500; overflow-wrap: anywhere; user-select: text; }
  textarea {
    box-sizing: border-box;
    display: block;
    width: 100%;
    min-width: 0;
    color: var(--fg);
    font: inherit;
    border: 0;
    background: var(--field);
    border-radius: var(--radius-control);
    padding: var(--control-padding);
    line-height: 1.5;
    overflow-wrap: anywhere;
    resize: vertical;
  }
  .subject { field-sizing: content; min-height: var(--control-height); }
  .path { user-select: text; overflow-wrap: anywhere; }
  .error { color: var(--danger); }
  .quiet { color: var(--accent); min-height: 40px; min-width: 40px; padding: 0 4px; }
  footer { justify-content: flex-end; flex-wrap: wrap; }
  footer button { min-height: 44px; padding: 0 12px; }
  :global(:root[data-device="phone"]) footer button { flex: 1 0 auto; }
  :global(:root[data-device="phone"]) footer .primary { flex-basis: 100%; }
  :global(:root[data-device="phone"]) textarea { font-size: var(--input-size); }
</style>
