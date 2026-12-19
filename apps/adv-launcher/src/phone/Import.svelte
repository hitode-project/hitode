<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import ImportForm from "../components/ImportForm.svelte";
  import PhoneImportFooter from "../components/PhoneImportFooter.svelte";
  import PhoneImportHeader from "../components/PhoneImportHeader.svelte";
  import PhoneImportPage from "../components/PhoneImportPage.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import { ImportPick } from "../lib/import-flow.svelte";
  import { nav } from "../lib/nav.svelte";
  import { appearance } from "../lib/prefs.svelte";

  const pick = new ImportPick();
  const floating = $derived(appearance.cardPanels);
</script>

<PhoneImportPage>
  {#if floating}
    <PhoneSettingsHeader label={t("取消添加")} title={t("添加游戏")} onback={() => nav.back()} />
  {:else}
    <PhoneImportHeader label={t("取消添加")} onclose={() => nav.back()} />
  {/if}
  <main class="scroll">
    <ImportForm {pick} phone />
  </main>
  <PhoneImportFooter>
    {#if floating}<button class="secondary" onclick={() => nav.back()}>{t("取消")}</button>{/if}
    <button class="primary" disabled={pick.adding || (!pick.addedId && !pick.canAdd)} onclick={() => void pick.add()}>{pick.adding ? t("正在添加…") : pick.addedId ? t("开始游戏") : pick.chosenInLibrary !== null ? t("在游戏库中查看") : t("添加到游戏库")}</button>
  </PhoneImportFooter>
</PhoneImportPage>

<style>
  main {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 8px calc(var(--safe-right) + 16px) calc(var(--safe-bottom) + 104px) calc(var(--safe-left) + 16px);
    scrollbar-width: none;
  }
</style>
