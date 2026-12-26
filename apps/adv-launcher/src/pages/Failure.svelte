<script lang="ts">
  import FailureReport from "../components/FailureReport.svelte";
  import Icon from "../components/Icon.svelte";
  import ReportBackdrop from "../components/ReportBackdrop.svelte";
  import { t } from "../lib/i18n.svelte";
  import { failures } from "../lib/failures.svelte";
  import { runs } from "../lib/launch.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { ReceiptHistory } from "../lib/receipts.svelte";
  import { failureLabel } from "../lib/report-form.svelte";

  let { gameId }: { gameId: string } = $props();
  const history = new ReceiptHistory();
  const game = $derived(library.get(gameId));
  const entry = $derived(failures.entries.find((item) => item.id === gameId));
  const summary = $derived(runs.summaryOf(gameId) ?? entry?.report);
</script>

<div class="failure">
  <ReportBackdrop coverUrl={game?.coverUrl} cover={game?.cover ?? "cv1"} dim />
  <main class="scroll">
    <section>
      <div class="title"><Icon name="warning" size={18} />{game?.title ?? t("找不到这个游戏")}</div>
      <h1>{t(summary?.timeline?.frames ? "游戏意外停止了" : "游戏未能启动")}</h1>
      <p>{summary?.failure?.code === "0xc0000005" ? t("内存访问异常（0xc0000005）") : failureLabel(summary)}</p>
      <div class="actions">
        {#if game}<button class="primary" onclick={() => nav.replace({ name: "launch", gameId })}>{t("再试一次")}</button>{/if}
        <button class="secondary" onclick={() => nav.home()}>{t("返回游戏库")}</button>
      </div>
      {#if failures.pending.has(gameId)}
        <p role="status">{t("正在整理诊断信息…")}</p>
      {:else if failures.unavailable.has(gameId) || !entry}
        <p role="alert">{t("无法生成完整报告")}</p>
        <button class="quiet" onclick={() => nav.go({ name: "report", gameId })}>{t("报告问题…")}</button>
      {:else}
        <p>{t(failures.stored ? "诊断报告已保存在本机" : "报告仅在本次打开期间可用，请立即导出")}</p>
        <FailureReport {entry} {game} {history} />
      {/if}
    </section>
  </main>
</div>

<style>
  .failure { position: relative; height: 100%; flex: 1; min-width: 0; }
  main { position: relative; display: flex; box-sizing: border-box; height: 100%; overflow: auto;
    padding: calc(var(--safe-top) + 30px) calc(var(--safe-right) + 18px) calc(var(--safe-bottom) + 22px) calc(var(--safe-left) + 18px); }
  section { margin: auto; box-sizing: border-box; width: min(100%, 460px); padding: clamp(20px, 5vw, 32px); border-radius: var(--panel-radius);
    background: var(--panel); box-shadow: var(--shadow); overflow-wrap: anywhere; }
  .title { display: flex; align-items: center; gap: 8px; font-size: 14px; color: var(--fg2); }
  h1 { margin: 16px 0 8px; font-size: 24px; }
  p { margin: 0 0 12px; color: var(--fg2); font-size: 14px; line-height: 1.5; }
  .actions { display: flex; flex-wrap: wrap; gap: 10px; margin: 22px 0; }
  .actions button { min-height: 44px; flex: 1; }
</style>
