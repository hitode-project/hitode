<script lang="ts">
  import { returnFocus } from "../lib/dialog-focus";
  import { pickComponentFile } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { COMPONENT_SOURCES } from "../lib/redist";
  import { runtimeInstall, win64Prompt } from "../lib/runtime-install.svelte";
  import { pop } from "../lib/transitions";
  import ComponentProgress from "./ComponentProgress.svelte";

  const request = $derived(win64Prompt.request);
  const installing = $derived(runtimeInstall.step !== null);
  let error = $state("");

  /** Back out of the download first, then of adding the programs. */
  function back(): void {
    if (installing) runtimeInstall.cancel();
    else request?.resolve(false);
  }

  function open(dialog: HTMLDialogElement): () => void {
    error = "";
    const restore = returnFocus(dialog);
    dialog.showModal();
    const off = nav.onBack(() => { back(); return true; }, () => dialog);
    return () => {
      off();
      dialog.close();
      restore();
    };
  }

  async function install(pick: boolean): Promise<void> {
    const active = request;
    if (!active || installing) return;
    error = "";
    try {
      const file = pick ? await pickComponentFile() : undefined;
      if (file === null || win64Prompt.request !== active) return;
      if (await runtimeInstall.install("wine-x64", file)) active.resolve(true);
    } catch (e) {
      error = String(e);
    }
  }
</script>

<!-- Offers the Win64 half of Wine before 64-bit programs are added without it. -->
{#if request}
  <dialog {@attach open} transition:pop aria-labelledby="component-title" aria-describedby="component-text"
    oncancel={(e) => { e.preventDefault(); back(); }}>
    <h2 id="component-title">{t("需要下载 64 位组件")}</h2>
    <p id="component-text">
      {request.programs > 1
        ? t("所选的 {0} 个程序是 64 位的，下载组件后才能运行。", request.programs)
        : t("所选程序是 64 位的，下载组件后才能运行。")}
    </p>
    <small>{t(COMPONENT_SOURCES["wine-x64"])}</small>
    {#if error}<small role="alert">{error}</small>{/if}
    {#if installing}
      <div class="progress"><ComponentProgress /></div>
      <div class="actions">
        <button class="secondary" disabled={runtimeInstall.step?.stage === "install"} onclick={back}>{t("取消下载")}</button>
      </div>
    {:else}
      <button class="quiet file" onclick={() => void install(true)}>{t("从本地导入…")}</button>
      <div class="actions">
        <button class="quiet" onclick={back}>{t("取消")}</button>
        <button class="secondary" onclick={() => request.resolve(true)}>{t("仅添加")}</button>
        <button class="primary" data-pad-default onclick={() => void install(false)}>{t("下载并添加")}</button>
      </div>
    {/if}
  </dialog>
{/if}

<style>
  dialog {
    box-sizing: border-box;
    width: min(440px, calc(100% - 32px));
    padding: var(--section-padding);
    color: var(--fg);
    background: var(--pop);
    border: 0;
    border-radius: var(--dialog-radius);
    box-shadow: var(--dialog-shadow);
  }
  dialog::backdrop { background: var(--scrim); }
  h2 { margin: 0 0 10px; font-size: 17px; line-height: 1.35; font-weight: 600; }
  p { margin: 0 0 8px; font-size: 14px; line-height: 1.6; overflow-wrap: anywhere; }
  small { display: block; font-size: var(--text-caption); line-height: 1.5; color: var(--fg3); overflow-wrap: anywhere; }
  small[role="alert"] { margin-top: 8px; color: var(--danger); }
  .file { margin: 10px 0 0 -10px; padding-inline: 10px; }
  .progress { margin-top: var(--section-gap); }
  .actions { display: flex; align-items: center; justify-content: flex-end; flex-wrap: wrap; gap: var(--inline-gap); margin-top: var(--section-gap); }
</style>
