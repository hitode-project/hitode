<script lang="ts">
  import AddGameButton from "./AddGameButton.svelte";
  import EmptyStack from "./EmptyStack.svelte";
  import { t } from "../lib/i18n.svelte";
</script>

<main class="empty">
  <EmptyStack />
  <h2>{t("添加游戏文件夹")}</h2>
  <div class="actions">
    <AddGameButton />
  </div>
</main>

<style>
  .empty {
    flex: 1 1 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
    padding: 0 24px 96px;
  }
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
    gap: 8px;
    margin-top: 28px;
  }
</style>
