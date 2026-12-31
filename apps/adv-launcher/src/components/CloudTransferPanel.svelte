<script lang="ts">
  import Icon from "./Icon.svelte";
  import { bundleQr } from "../lib/pairing-qr";
  import SecretField from "./SecretField.svelte";
  import CloudPanel from "./CloudPanel.svelte";
  import { t } from "../lib/i18n.svelte";
  import { cloudSync, labelFor, exportCloudBundle, importCloudBundle } from "../lib/save-sync.svelte";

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
  const canImport = $derived(!busy && !!importBundleText.trim() && (!importNeedsCode || !!importProtectCode.trim()));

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
          ? t("已复制加密配置，请单独发送保护码。")
          : t("已复制云同步配置");
      } catch {
        notice = t("请手动复制生成的配置。");
      }
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function submitImportCloud(additional: boolean) {
    const raw = importBundleText.trim();
    if (busy || !raw || (importNeedsCode && !importProtectCode.trim())) return;
    busy = true;
    error = notice = "";
    try {
      await importCloudBundle(raw, importProtectCode, additional);
      importBundleText = importProtectCode = "";
      done = true;
      notice = t("已导入云同步配置");
      await cloudSync.configurationSaved(true);
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

<CloudPanel title={target?.title ?? t("导入同步配置")} focus={target ? "summary" : "textarea"}
  {busy} {error} {notice} {done} {onclose}>
  {#if target}
    <p class="meta">{t("配置含登录凭据和加密口令，仅分享给可信设备。")}</p>
    <details>
      <summary class="sync-disclosure" tabindex="0">
        {exportProtectCode.trim() ? t("已设置传输保护码") : t("传输保护码（可选）")}
        <Icon name="chevron-down" size={14} />
      </summary>
      <SecretField label={t("传输保护码")} {busy} onerror={e => error = e}
        bind:value={() => exportProtectCode, v => { exportProtectCode = v; exportedBundle = ""; }} />
      <div class="toolbar">
        <button class="quiet" type="button" disabled={busy} onclick={fillRandomProtectCode}>{t("随机 6 位码")}</button>
      </div>
    </details>
    {#if exportedBundle}
      {#await bundleQr(exportedBundle).catch(() => "") then qr}
        {#if qr}<img src={qr} alt={t("云同步配置二维码")} class="qr" />{/if}
      {/await}
      <textarea
        class="field mono bundle-box"
        rows="3"
        aria-label={t("导出云同步配置")}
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
      {#if !cloudSync.enabled || cloudSync.repositories.length < 7}
        <button class="primary" disabled={!canImport} onclick={() => void submitImportCloud(cloudSync.enabled)}>
          {cloudSync.enabled ? t("添加为新位置") : t("导入并保存")}
        </button>
      {/if}
      {#if cloudSync.status?.enabled}
        <button class="quiet replace" disabled={!canImport} onclick={() => void submitImportCloud(false)}>
          {t("替换「{0}」", labelFor(cloudSync.status.backend))}
        </button>
      {/if}
    {/if}
  {/snippet}
</CloudPanel>

<style>
  .replace { overflow-wrap: anywhere; white-space: normal; max-width: 100%; }
  .qr { width: min(100%, 22rem); align-self: center; }
  .toolbar { margin-top: var(--inline-gap); }
  .meta {
    margin: 0;
    font-size: var(--text-caption);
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
    font-size: var(--text-caption);
    line-height: 1.45;
    word-break: break-all;
  }
</style>
