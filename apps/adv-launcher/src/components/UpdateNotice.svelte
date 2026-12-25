<script lang="ts">
  import Notice from "./Notice.svelte";
  import { t } from "../lib/i18n.svelte";
  import { updates } from "../lib/updates.svelte";

  const release = $derived(updates.notice);
  const progressText = $derived.by(() => {
    switch (updates.installState) {
      case "downloading":
        return updates.percent !== null ? t("正在下载更新… {0}%", updates.percent) : t("正在下载更新…");
      case "verifying":
        return t("正在校验签名…");
      case "installing":
        return t("正在安装更新…");
      case "restarting":
        return t("正在重启…");
      default:
        return "";
    }
  });
</script>

{#if release}
  <Notice onclose={updates.installing ? undefined : () => (updates.dismissed = release.latest)}>
    {#if updates.installing}{progressText}
    {:else if updates.installError}{t("自动更新失败，请重试或手动下载")}
    {:else}{t("有新版本 {0}", release.latest ?? "")}
    {/if}
    {#snippet actions()}
      {#if release.canInstall && !updates.installing}
        <button class="action" onclick={() => updates.install()}>
          {updates.installError ? t("重新更新") : t("立即更新")}
        </button>
      {/if}
      {#if !updates.installing}
        <a href={release.url} target="_blank" rel="noreferrer">
          {release.canInstall && !updates.installError ? t("更新说明") : t("前往下载")}
        </a>
      {/if}
    {/snippet}
  </Notice>
{/if}
