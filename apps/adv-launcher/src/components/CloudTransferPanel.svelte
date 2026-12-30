<script lang="ts">
  import { bundleQr } from "../lib/pairing-qr";
  import SecretField from "./SecretField.svelte";
  import CloudPanel from "./CloudPanel.svelte";
  import { t } from "../lib/i18n.svelte";
  import { cloudSync, exportCloudBundle, importCloudBundle } from "../lib/save-sync.svelte";

  let { target, busy = $bindable(), onclose }: {
    target: { id: string | null; title: string } | null;
    busy: boolean;
    onclose: () => void;
  } = $props();

  let error = $state("");
  let notice = $state("");
  let done = $state(false);
  let exportProtectCode = $state("");
  let exportedBundle = $state("");
  let importBundleText = $state("");
  let importProtectCode = $state("");
  const importNeedsCode = $derived(importBundleText.trim().startsWith("hitode-cloud://v2e#"));

  function fillRandomProtectCode() {
    const buf = new Uint32Array(1);
    crypto.getRandomValues(buf);
    exportProtectCode = String((buf[0] ?? 0) % 1_000_000).padStart(6, "0");
    exportedBundle = "";
  }

  async function copyCloudBundle() {
    if (busy || !target) return;
    busy = true;
    error = "";
    notice = "";
    try {
      const bundle = await exportCloudBundle(exportProtectCode, target.id);
      exportedBundle = bundle;
      try {
        await navigator.clipboard.writeText(bundle);
        notice = exportProtectCode.trim()
          ? t("已复制加密后的存档仓库配置，请将保护码另行告知另一台设备")
          : t("已复制存档仓库配置");
      } catch {
        notice = t("已生成存档仓库配置，请从下方手动复制");
      }
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function submitImportCloud(additional = false) {
    const raw = importBundleText.trim();
    if (busy || !raw || (importNeedsCode && !importProtectCode.trim())) return;
    busy = true;
    error = notice = "";
    try {
      await importCloudBundle(raw, importProtectCode, additional);
      importBundleText = importProtectCode = "";
      done = true;
      notice = t("已导入存档仓库配置");
      await cloudSync.configurationSaved(true);
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

<CloudPanel title={target?.title ?? t("导入存档仓库配置")} focus="input, textarea"
  {busy} {error} {notice} {done} {onclose}>
  <p class="meta">{t("局域网内已配对的设备可直接使用「发送仓库配置…」，无需复制配置或保护码。")}</p>
  {#if target}
    <details>
      <summary>{t("通过聊天软件发送时可设传输保护码（可选）")}</summary>
      <SecretField label={t("传输保护码（可选）")} {busy} onerror={e => error = e}
        bind:value={() => exportProtectCode, v => { exportProtectCode = v; exportedBundle = ""; }} />
      <button class="quiet" type="button" disabled={busy} onclick={fillRandomProtectCode}>
        {t("随机 6 位码")}
      </button>
    </details>
    {#if exportedBundle}
      {#await bundleQr(exportedBundle).catch(() => "") then qr}
        {#if qr}<img src={qr} alt={t("存档仓库配置二维码")} style="width: min(100%, 360px); align-self: center" />{/if}
      {/await}
      <textarea
        class="field mono bundle-box"
        rows="3"
        aria-label={t("导出存档仓库配置")}
        readonly
        value={exportedBundle}
        onclick={(e) => (e.currentTarget as HTMLTextAreaElement).select()}
      ></textarea>
    {/if}
  {:else}
    <div class="form-stack">
      <label class="form-row">
        <span class="meta">{t("配置内容")}</span>
        <textarea
          class="field mono bundle-box"
          rows="3" disabled={busy}
          placeholder="hitode-cloud://..."
          bind:value={importBundleText}
        ></textarea>
      </label>
      {#if importNeedsCode}
        <SecretField label={t("传输保护码")} {busy} onerror={e => error = e} bind:value={importProtectCode} />
      {/if}
    </div>
  {/if}

  {#snippet actions()}
    {#if target}
      <button class="primary" disabled={busy} onclick={() => void copyCloudBundle()}>
        {t("复制配置")}
      </button>
    {:else}
      <button
        class="primary"
        disabled={busy || !importBundleText.trim() || (importNeedsCode && !importProtectCode.trim())}
        onclick={() => void submitImportCloud()}
      >
        {cloudSync.enabled ? t("替换主仓库") : t("导入并保存")}
      </button>
      {#if cloudSync.enabled && cloudSync.repositories.length < 7}
        <button class="quiet" disabled={busy || !importBundleText.trim() || (importNeedsCode && !importProtectCode.trim())}
          onclick={() => void submitImportCloud(true)}>{t("导入为附加仓库")}</button>
      {/if}
    {/if}
  {/snippet}
</CloudPanel>

<style>
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  .form-stack {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .form-row {
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }
  .field { width: 100%; }
  .bundle-box {
    height: auto;
    min-height: calc(2 * var(--action-height));
    padding: 8px 10px;
    resize: vertical;
    font-size: 12px;
    line-height: 1.45;
    word-break: break-all;
  }
</style>
