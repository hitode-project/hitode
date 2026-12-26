<script lang="ts">
  import FailureReport from "../components/FailureReport.svelte";
  import Icon from "../components/Icon.svelte";
  import ReportHistory from "../components/ReportHistory.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { device } from "../lib/device.svelte";
  import { deleteFailures, failures, type CrashEntry } from "../lib/failures.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { ReceiptHistory } from "../lib/receipts.svelte";
  import { failureLabel } from "../lib/report-form.svelte";
  import { textLang } from "../lib/text-lang";

  const history = new ReceiptHistory();
  let dialog: HTMLDialogElement;
  let confirmingClear = $state(false);
  let failed = $state<CrashEntry | "all" | null>(null);

  $effect(() => {
    if (confirmingClear) return nav.onBack(() => { dialog.close(); return true; });
  });

  function askClear() {
    confirmingClear = true;
    failed = null;
    dialog.showModal();
  }

  function remove(target: CrashEntry | "all") {
    failed = deleteFailures(target) ? null : target;
    if (target === "all" && !failed) dialog.close();
  }
</script>

<Subpage title={t("报告记录")} grouped>
  <section class="sec" aria-labelledby="sent-title">
    <div class="heading">
      <h2 id="sent-title">{t("匿名报告")}</h2>
    </div>
    <p>{t("可撤回从本机提交的报告。撤回不影响本地记录和 GitHub Issue。")}</p>
    <ReportHistory {history} />
  </section>
  <section class="sec" aria-labelledby="local-title">
    <div class="heading">
      <h2 id="local-title">{t("本地崩溃报告")}</h2>
      {#if failures.entries.length}
        <button class="quiet" onclick={askClear}>{t("清空本地记录")}</button>
      {/if}
    </div>
    {#if failures.entries.length}
      <p>{t("每款游戏只保留最近一次崩溃报告，不会自动上传。")}</p>
    {/if}
    {#each failures.entries as entry, i (entry)}
      {@const game = library.get(entry.id)}
      {@const title = game?.title ?? t("已移除的游戏")}
      {@const receipt = history.forCrash(entry)}
      <div class="crash">
        <details open={!device.phone && i === 0}>
          <summary>
            <span lang={textLang(title)}>{title}</span>
            {#if receipt}
              <span class="badge" class:pending={receipt.pending}>{receipt.pending ? t("提交未确认") : t("已匿名提交")}</span>
            {/if}
            <p>{new Date(entry.ended).toLocaleString()} · {failureLabel(entry.report)}</p>
          </summary>
          <FailureReport {entry} {game} {history} inHistory />
        </details>
        <button class="trash" aria-label={t("删除「{0}」的本地崩溃报告", title)} title={t("删除本地崩溃报告")} onclick={() => remove(entry)}>
          <Icon name="trash" size={18} />
        </button>
        {#if failed === entry}<p role="alert">{t("删除失败，请重试。")}</p>{/if}
      </div>
    {:else}
      <p>{t("暂无崩溃报告")}</p>
    {/each}
  </section>
</Subpage>

<dialog class="soft" bind:this={dialog} onclose={() => confirmingClear = false} aria-labelledby="delete-title" aria-describedby="delete-note">
  <h2 id="delete-title">{t("清空全部本地崩溃报告？")}</h2>
  <p id="delete-note">{t("此操作无法撤销。已提交的匿名报告仍可单独撤回。")}</p>
  {#if failed === "all"}<p role="alert">{t("删除失败，请重试。")}</p>{/if}
  <div class="actions">
    <button class="secondary" data-pad-default onclick={() => dialog.close()}>{t("取消")}</button>
    <button class="primary destructive-button" onclick={() => remove("all")}>{t("确认清空")}</button>
  </div>
</dialog>

<style>
  .heading { display: flex; align-items: center; gap: 4px; flex-wrap: wrap; }
  @container (min-width: 800px) {
    .heading { min-height: 44px; }
  }
  h2 { margin: 0 auto 0 0; font-size: 16px; }
  .heading button { min-height: 44px; box-sizing: border-box; }
  .trash:hover, .trash:active, [role="alert"] { color: var(--danger); }
  p { margin: 6px 0 0; color: var(--fg2); font-size: 13px; line-height: 1.55; overflow-wrap: anywhere; }
  .crash { position: relative; margin-top: 12px; border-top: 1px solid var(--line); }
  .trash {
    all: unset; position: absolute; top: 2px; right: -8px; width: 44px; height: 44px;
    display: grid; place-items: center; cursor: pointer; color: var(--fg2); border-radius: 50%;
  }
  .trash:hover { background: var(--hover); }
  .trash:focus-visible { outline: 2px solid var(--accent); }
  summary { cursor: pointer; padding: 12px 40px 12px 0; overflow-wrap: anywhere; font-size: 15px; font-weight: 500; }
  summary p { margin-top: 3px; font-size: 12px; font-weight: 400; }
  .badge { display: inline-block; margin-left: 6px; padding: 3px 9px; border-radius: 12px; font-size: 12px; color: var(--accent); background: var(--field); }
  .badge.pending { color: var(--fg2); }
  dialog {
    box-sizing: border-box; color: var(--fg); background: var(--pop); border: 1px solid var(--line);
    border-radius: 16px; padding: 22px; width: min(420px, calc(100% - 32px));
  }
  dialog::backdrop { background: rgba(0, 0, 0, 0.42); }
  .actions { display: flex; justify-content: flex-end; flex-wrap: wrap; gap: 10px; margin-top: 18px; }
  .actions button { min-height: 44px; }
  .destructive-button { background: var(--danger); }
  :global(:root[data-theme="dark"]) .destructive-button { color: var(--bg); }
</style>
