<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { invokeHost } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { accessTranslationCredentials, translationError, type TranslationConfig } from "../lib/translation";
  import SettingsSeg from "./SettingsSeg.svelte";

  let { config, onclose, onimport }: {
    config: TranslationConfig;
    onclose: () => void;
    onimport: (config: TranslationConfig) => void;
  } = $props();

  type Mode = "export" | "import";
  let mode = $state<Mode>("import");
  let password = $state("");
  let bundle = $state("");
  let busy = $state(false);
  let copied = $state(false);
  let error = $state("");
  const exporting = $derived(mode === "export");

  function choose(next: Mode) {
    if (next === mode) return;
    mode = next;
    password = bundle = error = "";
    copied = false;
  }

  async function transfer() {
    busy = true;
    error = "";
    try {
      if (exporting) {
        bundle = await accessTranslationCredentials(config, { kind: "export", password }) ?? "";
        password = "";
      } else {
        onimport(await invokeHost<TranslationConfig>("import_translation_profiles", { bundle, password }));
      }
    } catch (reason) {
      error = translationError(reason);
    } finally {
      busy = false;
    }
  }

  async function copyBundle() {
    try {
      await navigator.clipboard.writeText(bundle);
      copied = true;
      error = "";
    } catch {
      error = t("无法写入剪贴板，请手动复制");
    }
  }
</script>

<fieldset disabled={busy}>
  <header>
    <h2 id="subtitle-service">{t("迁移提供方")}</h2>
    <button class="quiet" onclick={onclose}>{t("关闭")}</button>
  </header>
  {#if config.profileId}
    <SettingsSeg variant={device.touch ? "phone" : "page"} label={t("迁移提供方")}
      value={mode} onpick={choose} options={[{ value: "import", label: t("导入") }, { value: "export", label: t("加密导出") }]} />
  {/if}
  <p>{exporting ? t("包含全部提供方和密钥。请设置强密码，并与加密配置分开传递。") : t("粘贴另一台设备导出的加密配置。导入会新增提供方，保留本机配置。")}</p>
  {#if !exporting || bundle}
    <label>
      {t("加密配置")}
      <textarea rows="4" bind:value={bundle} readonly={exporting} spellcheck="false" autocapitalize="none" autocomplete="off"></textarea>
    </label>
  {/if}
  {#if exporting && bundle}
    <button class="primary" onclick={copyBundle}>{copied ? t("已复制") : t("复制")}</button>
  {:else}
    <label>
      {t("迁移密码")}
      <span class="field input-wrap"><input type="password" autocomplete="off" bind:value={password} /></span>
    </label>
    <button class="primary" disabled={!password.trim() || (!exporting && !bundle.trim())} onclick={transfer}>
      {exporting ? t("加密导出") : t("导入")}
    </button>
  {/if}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
</fieldset>

<style>
  fieldset { display: grid; gap: 12px; border: 0; min-width: 0; margin: 0; padding: 0; font-size: 13px; }
  header { display: flex; justify-content: space-between; align-items: center; }
  h2 { margin: 0; color: var(--fg3); font-size: 12px; font-weight: 500; }
  .quiet { color: var(--accent); min-height: 44px; }
  p { margin: 0; color: var(--fg2); line-height: 1.5; }
  .field, textarea { margin-top: 6px; }
  textarea {
    box-sizing: border-box; width: 100%; padding: 10px 12px; border: 0; border-radius: 12px;
    background: var(--field); color: var(--fg); resize: vertical; overflow-wrap: anywhere; font-size: 13px;
  }
  textarea:focus { outline: 2px solid var(--accent); }
  .error { color: var(--danger); }
  .primary { min-height: 44px; }
</style>
