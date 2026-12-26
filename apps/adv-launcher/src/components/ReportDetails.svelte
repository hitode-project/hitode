<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { EDITION_LIMIT, NOTE_LIMIT } from "../lib/report";
  import { FEEDBACK_HINT, type ReportForm } from "../lib/report-form.svelte";
  import FeedbackMail from "./FeedbackMail.svelte";
  import Icon from "./Icon.svelte";

  let { form }: { form: ReportForm } = $props();
  let mail: FeedbackMail;
</script>

<FeedbackMail bind:this={mail} />

<div class="details">
  <div class="edition">
    <div class="heading">
      <label for="report-edition">{t("游戏版本与补丁")} <span class="required" aria-hidden="true">*</span></label>
      <label class="unknown">
        <input type="checkbox" bind:checked={form.editionUnknown} disabled={form.sending} />
        {t("不清楚")}
      </label>
    </div>
    <span id="edition-required" hidden>{t("匿名提交必填")}</span>
    <input
      id="report-edition"
      type="text"
      aria-describedby="edition-required edition-hint"
      required={!form.editionUnknown}
      placeholder={t("如 Steam 版 v1.2 + 汉化补丁 v2.0")}
      maxlength={EDITION_LIMIT}
      disabled={form.editionUnknown || form.sending}
      value={form.editionUnknown ? t("不清楚") : form.edition}
      oninput={(event) => form.edition = event.currentTarget.value}
    />
    <small id="edition-hint">{t("请填写本次游玩的版本。没打补丁可写「初回版 v1.0，无补丁」。")}</small>
  </div>
  {#if form.reportHint}
    <p id="report-hint">{form.reportHint}</p>
  {/if}
  <textarea
    rows="2"
    aria-label={t("补充说明（可选）")}
    aria-describedby={form.reportHint ? "report-hint" : undefined}
    placeholder={t("补充说明（可选）")}
    bind:value={form.note}
    maxlength={NOTE_LIMIT}
    disabled={form.sending}
  ></textarea>
  {#if form.text.overflow}
    <small role="alert">{t("版本与补丁已计入备注，请再删减 {0} 个字符。", form.text.overflow)}</small>
  {/if}
  <div class="channels">
    <button onclick={() => mail.open(form)} disabled={!form.canDeliver}>
      <Icon name="mail" size={16} />{t("邮件反馈")}
    </button>
    <button onclick={() => form.openIssue()} disabled={!form.canDeliver}>
      GitHub Issue <Icon name="exit" size={14} />
    </button>
  </div>
  <small>{t(FEEDBACK_HINT)}</small>
</div>

<style>
  .details, .edition {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: var(--inline-gap);
  }
  .details {
    font-size: var(--text-body);
    line-height: 1.5;
    color: var(--fg2);
    overflow-wrap: anywhere;
  }
  p { margin: 0; }
  .edition { gap: var(--label-gap); }
  .heading, .unknown {
    display: flex;
    align-items: center;
    gap: var(--label-gap);
  }
  .heading { justify-content: space-between; color: var(--fg); }
  .required { color: var(--danger); font-weight: 600; }
  .unknown { cursor: pointer; flex: none; min-height: var(--control-height); }
  .unknown input { margin: 0; accent-color: var(--accent-fill); }
  input[type="text"], textarea {
    box-sizing: border-box;
    min-width: 0;
    min-height: var(--control-height);
    padding: var(--inline-gap) var(--control-padding);
    border: 0;
    border-radius: var(--radius-control);
    background: var(--field);
    font: inherit;
    font-size: var(--input-size);
    color: var(--fg);
  }
  input:disabled { color: var(--fg3); }
  textarea { resize: none; }
  input::placeholder, textarea::placeholder { color: var(--fg3); }
  .channels { display: flex; flex-wrap: wrap; gap: var(--label-gap) var(--section-gap); }
  button {
    all: unset; display: inline-flex; align-items: center; gap: var(--label-gap); min-height: var(--control-height);
    color: var(--accent); font-weight: 500; cursor: pointer; border-radius: var(--radius-control);
  }
  button:disabled { color: var(--fg3); cursor: default; }
  button:hover:not(:disabled) { text-decoration: underline; }
  small { color: var(--fg2); font-size: var(--text-caption); font-weight: 400; }
  small[role="alert"] { color: var(--danger); }
  input:focus-visible, textarea:focus-visible, button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  :global(:root[data-device="phone"]) :is(input[type="text"], textarea, button, .unknown) {
    min-height: 44px;
  }
  :global(:root[data-device="phone"]) button { font-size: var(--text-lead); }
</style>
