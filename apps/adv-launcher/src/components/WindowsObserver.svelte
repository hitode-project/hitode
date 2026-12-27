<script lang="ts">
  import { invokeHost } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";

  type Report = {
    mode: "direct" | "installed" | "session" | "unavailable" | "cancelled" | "failed" | "busy";
    file: boolean;
    registry: boolean;
    incomplete: boolean;
  };

  let { disabled = false }: { disabled?: boolean } = $props();
  let busy = $state(false);
  let report = $state<Report>();
  const verified = $derived(
    report && ["direct", "installed", "session"].includes(report.mode)
      && report.file && report.registry && !report.incomplete,
  );

  async function check(authorize: boolean) {
    if (disabled || busy) return;
    busy = true;
    report = undefined;
    try {
      report = await invokeHost<Report>("windows_check_observer", { authorize });
    } catch {
      report = { mode: "failed", file: false, registry: false, incomplete: true };
    } finally {
      busy = false;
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

<div class="observer" aria-busy={busy}>
  <div class="row">
    <strong>{t("存档进程追踪（ETW）")}</strong>
    <div class="actions">
      <button type="button" class="secondary" disabled={busy || disabled} onclick={() => check(false)}>
        {t("运行自检")}
      </button>
      {#if !verified}
        <button type="button" class="quiet" disabled={busy || disabled} onclick={() => check(true)}>
          {t("本次授权并自检")}
        </button>
      {/if}
    </div>
  </div>
  <p>{t("识别游戏写入的存档位置。自检会创建临时文件和注册表项，完成后自动清理。")}</p>
  <div class="status" role="status">
    {#if busy}
      {t("正在检查文件和注册表追踪…")}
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
    <p>{t("本次授权可能需要 Windows 管理员确认，完全退出 Hitode 后失效。")}</p>
  {/if}
  {#if !verified || report?.mode === "session"}
    <p>{t("如需长期启用，请在默认目录为所有用户安装 Hitode。")}</p>
  {/if}
</div>

<style>
  .observer { padding: 12px 0; font-size: 12px; line-height: 1.5; color: var(--fg3); }
  .row, .actions { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .row { justify-content: space-between; }
  strong { color: var(--fg); font-size: 14px; font-weight: 500; }
  p { margin: 4px 0 0; }
  .status { color: var(--fg); }
  .status:not(:empty) { margin-top: 6px; }
  .secondary { height: auto; min-height: 32px; padding: 5px 12px; font-size: 13px; }
  .quiet { color: var(--accent); }
  button:disabled { cursor: default; opacity: .6; }
</style>
