<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { nav } from "../lib/nav.svelte";
  import AddGameButton from "./AddGameButton.svelte";
  import EmptyStack from "./EmptyStack.svelte";
  import { t } from "../lib/i18n.svelte";
</script>

<main class="empty">
  <EmptyStack />
  <h2>{t("添加游戏文件夹")}</h2>
  <div class="actions">
    <AddGameButton />
    {#if device.saveSync}
      <button class="quiet" onclick={() => nav.go({ name: "save-sync" }, { onboarding: true })}>
        {t("从其他设备导入游戏库与配置")}
      </button>
      <button class="quiet" onclick={() => nav.go({ name: "save-sync" }, { importLibrary: true })}>
        {t("从备份文件导入游戏库…")}
      </button>
    {/if}
  </div>
</main>

<style>
  .empty {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    overflow-y: auto;
    justify-content: safe center;
    text-align: center;
    padding: 16px 24px calc(var(--safe-bottom) + clamp(16px, 8vh, 96px));
  }
  .actions .quiet { max-width: 100%; white-space: normal; }
  h2 {
    margin: 0;
    font-size: 24px;
    line-height: 1.3;
    font-weight: 600;
  }
  .actions {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    max-width: min(100%, 28rem);
    margin-top: 28px;
  }
</style>
