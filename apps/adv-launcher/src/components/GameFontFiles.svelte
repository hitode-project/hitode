<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";

  /** A game's imported and shipped font files, shared by both settings screens. */
  let { form }: { form: GameForm } = $props();
  const setup = $derived(form.setup);

  const fileName = (path: string) => path.split(/[\\/]/).pop() ?? path;
  const families = (names: string[]) => names.join(t("、"));
</script>

<!-- Files put in the folder while the launcher was in the background show on return. -->
<svelte:window onfocus={() => void form.readFonts()} />


<div class="row">
  <span class="t">{t("字体文件")}</span>
  <span class="val">{t("启动游戏时安装")}</span>
</div>
{#each setup.fontFiles as file (file.path)}
  {@const gone = form.unavailableFonts.includes(file.path)}
  <div class="row sm">
    <span class="name ellipsis" title={file.path}>{fileName(file.path)}</span>
    <span class="val ellipsis" class:gone>{gone ? t("文件丢失") : families(file.families)}</span>
    <button class="quiet end" aria-label={t("移除 {0}", fileName(file.path))} onclick={() => form.removeFont(file.path)}>{t("移除")}</button>
  </div>
{/each}
{#each form.shippedFonts as file (file.path)}
  <div class="row sm">
    <span class="name ellipsis" title={file.path}>{file.path}</span>
    <span class="val ellipsis">{families(file.families)}</span>
    <span class="tag">{t("游戏自带")}</span>
  </div>
{/each}
{#each form.driveFonts as file (file.path)}
  <div class="row sm">
    <span class="name ellipsis" title={file.path}>{file.path}</span>
    <span class="val ellipsis">{families(file.families)}</span>
    <span class="tag">{t("C 盘")}</span>
  </div>
{/each}
<div class="row sm">
  <button class="quiet start" onclick={() => form.importFont()}>{t("导入字体文件…")}</button>
  <span class="t"></span>
  <button class="quiet end" onclick={() => form.openFontsFolder()}>{t("打开 C 盘字体文件夹")}</button>
</div>

<style>
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 52px;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
  }
  .row.sm {
    min-height: 44px;
    gap: 10px;
  }
  .t {
    flex: 1 1 auto;
    min-width: 0;
  }
  .val {
    min-width: 0;
    font-size: 12px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .row.sm .val {
    flex: 1 1 0;
  }
  .gone {
    color: var(--danger);
  }
  .name {
    flex: 0 1 auto;
    max-width: 50%;
    font-family: var(--font-mono);
    font-size: 13px;
  }
  .tag {
    flex: 0 0 auto;
    font-size: 12px;
    color: var(--fg3);
  }
  .start {
    margin-left: -10px;
  }
  .end {
    margin-right: -10px;
  }
</style>
