<script module lang="ts">
  import { invokeHost } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";

  type Report = {
    mode: "direct" | "installed" | "session" | "unavailable" | "cancelled" | "failed" | "busy";
    file: boolean;
    registry: boolean;
    incomplete: boolean;
  };

  // The check belongs to the launcher, even when the player changes pages.
  let pending = $state<"request" | "check">();
  let report = $state<Report>();
</script>

<script lang="ts">
  let { disabled = false }: { disabled?: boolean } = $props();
  const busy = $derived(!!pending);
  const verified = $derived(
    report && ["direct", "installed", "session"].includes(report.mode)
      && report.file && report.registry && !report.incomplete,
  );

  async function check(authorize: boolean) {
    if (disabled || busy) return;
    pending = authorize ? "request" : "check";
    report = undefined;
    try {
      report = await invokeHost<Report>("windows_check_observer", { authorize });
    } catch {
      report = { mode: "failed", file: false, registry: false, incomplete: true };
    } finally {
      pending = undefined;
    }
  }

  function problem(result: Report) {
    switch (result.mode) {
      case "busy": return t("请在游戏和文件操作结束后重试。");
      case "cancelled": return t("已取消本次授权。");
      case "unavailable": return t("进程追踪暂不可用，可尝试本次授权。");
      case "failed": return t("自检失败，请稍后重试。");
    }
    if (result.file && !result.registry) return t("只检测到文件写入，未检测到注册表写入。");
    if (!result.file && result.registry) return t("只检测到注册表写入，未检测到文件写入。");
    return t("自检记录不完整，请重试。");
  }
</script>

<div class="observer">
  <div class="row">
    <strong>{t("存档进程追踪（ETW）")}</strong>
    <div class="actions" aria-busy={busy}>
      <button type="button" class="secondary" disabled={busy || disabled} onclick={() => check(false)}>
        {t("运行自检")}
      </button>
      {#if report && !verified}
        <button type="button" class="quiet" disabled={busy || disabled} onclick={() => check(true)}>
          {t("本次授权并自检")}
        </button>
      {/if}
    </div>
  </div>
  <p>{t("启动游戏时自动追踪存档，无需先自检。自检使用的临时文件和注册表项会自动清理。")}</p>
  <div class="status" class:verified class:pending={busy} class:failed={!!report && !verified} role="status" aria-atomic="true">
    {#if busy}
      {t(pending === "request" ? "正在请求本次授权并检查追踪…" : "正在检查文件和注册表追踪…")}
    {:else if report && verified}
      {t("文件和注册表追踪均已验证。")}
      {#if report.mode === "session"}
        {t("本次授权在完全退出 Hitode 后失效。")}
      {:else if report.mode === "installed"}
        {t("正在使用已安装的追踪服务。")}
      {:else}
        {t("当前账户可直接追踪。")}
      {/if}
    {:else if report}
      {problem(report)} {t("仍可检测文件变化。")}
    {/if}
  </div>
  {#if !verified}
    <p>{t("若 Windows 需要授权，每次打开 Hitode 后最多自动询问一次。关闭到托盘可继续使用本次授权。")}</p>
  {/if}
  {#if !verified || report?.mode === "session"}
    <p>{t("如需长期启用，请在默认目录为所有用户安装 Hitode。")}</p>
  {/if}
</div>

<style>
  .observer { padding: 12px 0; font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); }
  .row, .actions { display: flex; align-items: center; gap: var(--label-gap); flex-wrap: wrap; }
  .row { justify-content: space-between; }
  strong { color: var(--fg); font-size: var(--text-lead); font-weight: 500; }
  p { margin: 4px 0 0; }
  .status { color: var(--fg); }
  .status:is(.verified, .pending, .failed) {
    margin-top: var(--inline-gap);
    padding: var(--control-padding);
    background: var(--control-fill);
    color: var(--accent);
    border-radius: var(--radius-control);
    font-size: var(--text-body);
    font-weight: 500;
  }
  .status.failed { color: var(--fg); }
  .secondary { height: auto; min-height: var(--action-height); padding: 5px var(--action-padding); font-size: var(--text-body); }
  .quiet { color: var(--accent); }
  button:disabled { cursor: default; opacity: .6; }
</style>
