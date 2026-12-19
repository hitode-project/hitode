<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import ImportForm from "../components/ImportForm.svelte";
  import { ImportPick } from "../lib/import-flow.svelte";
  import { nav } from "../lib/nav.svelte";

  const pick = new ImportPick();
</script>

<main class="scroll">
  <div class="col theme-panel">
    <ImportForm {pick} />
    <footer>
      <button class="secondary" onclick={() => nav.back()}>{t("取消")}</button>
      <button class="primary" disabled={pick.adding || (!pick.addedId && !pick.canAdd)} onclick={() => void pick.add()}>{pick.adding ? t("正在添加…") : pick.addedId ? t("开始游戏") : pick.chosenInLibrary !== null ? t("在游戏库中查看") : t("添加到游戏库")}</button>
    </footer>
  </div>
</main>

<style>
  main { flex: 1; min-height: 0; overflow: auto; }
  .col { max-width: 600px; margin: 0 auto; padding: 44px 32px 0; box-sizing: border-box; }
  footer {
    position: sticky;
    bottom: 0;
    z-index: 1;
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    padding: 20px 0 26px;
    background: var(--bg);
  }
  footer button { height: 44px; border-radius: 99px; }
  :global(:root[data-panels="cards"]) .col {
    margin: 34px auto;
    width: calc(100% - 60px);
    border-radius: var(--dialog-radius);
    padding-top: 30px;
    background-image: linear-gradient(var(--control-fill), transparent 50%);
  }
  :global([data-panels="cards"]) footer { background: var(--panel); }
  @media (min-width: 980px) {
    :global([data-panels="cards"]) .col:has(:global(.artwork)) { max-width: 820px; width: calc(100% - 140px); }
  }
</style>
