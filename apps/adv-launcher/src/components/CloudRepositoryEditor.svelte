<script lang="ts">
  import { onMount, tick, untrack } from "svelte";
  import CloudPanel from "./CloudPanel.svelte";
  import RepositoryFields from "./RepositoryFields.svelte";
  import SelectFace from "./SelectFace.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import {
    newRepository, repositoryBackend, repositoryDraft, repositorySecrets,
    type RepositoryDraft, type RepositoryKind,
  } from "../lib/repository";
  import {
    cloudSync, configureCloud, configureRepository, exportCloudPassphrase, generateCloudPassphrase,
    sameCloudBackendIdentity, testCloudConnection, testRepository,
    type PassphraseSource, type CloudConfigureInput, type CloudStatusView, type TrustedPeer,
  } from "../lib/save-sync.svelte";

  let { title, id, saved, sources, hubPeer, peers, busy = $bindable(), onclose }: {
    sources: PassphraseSource[];
    title: string;
    id: string | null;
    saved: CloudStatusView | null;
    hubPeer: string | undefined;
    peers: TrustedPeer[];
    busy: boolean;
    onclose: () => void;
  } = $props();

  // The parent keys each edit session. Background refreshes must not reset a draft.
  const primary = untrack(() => id === null && (saved !== null || !cloudSync.enabled));
  const targetFixed = $derived(id !== null);
  let draft = $state<RepositoryDraft>(untrack(() => saved ? repositoryDraft(saved.backend)
    : hubPeer !== undefined ? newRepository("hub", hubPeer) : newRepository("webDav")));
  let cloudEncrypt = $state(untrack(() => saved?.encrypt ?? true));
  let mounted = true;
  let done = $state(false);
  let error = $state("");
  let notice = $state("");
  let testingCloud = $state(false);
  const cloudKind = $derived(draft.kind);
  const backend = $derived(repositoryBackend(draft));
  let davPass = $state("");
  let s3SecretKey = $state("");
  const unavailable = $derived.by(() => {
    if (backend.kind === "hub") {
      const peer = backend.peer;
      return peer ? !peers.some((p) => p.deviceId === peer) : !device.windowsNative;
    }
    return cloudKind === "r2" && backend.kind === "s3" && !backend.endpoint;
  });
  let cloudPassphrase = $state("");
  let passphraseField = $state<HTMLInputElement>();
  let passphraseError = $state(false);
  let showPassphrase = $state(false);
  let revealedPassphrase = $state<string | null>(null);
  let editingPassphrase = $state(false);
  const sameSavedCloudBackend = $derived(sameCloudBackendIdentity(saved?.backend, backend));
  const source = untrack(() => !saved && hubPeer !== "" ? sources[0] : undefined);
  const reuse = $derived(source && !editingPassphrase ? source : null);
  const passphraseId = $derived(reuse ? (reuse.slot === "primary" ? null : reuse.slot) : id);
  const passphraseLocked = $derived(!!reuse ||
    Boolean(saved?.hasPassphrase && sameSavedCloudBackend && !editingPassphrase),
  );
  const canGeneratePassphrase = $derived(
    !passphraseLocked && !(sameSavedCloudBackend && saved?.knownRepoId),
  );

  onMount(() => {
    if (!saved && !source && hubPeer === undefined) void generateKey();
    return () => {
      mounted = false;
      davPass = s3SecretKey = cloudPassphrase = "";
      revealedPassphrase = null;
    };
  });

  function pickService(kind: RepositoryKind) {
    error = notice = "";
    davPass = "";
    s3SecretKey = "";
    cloudPassphrase = "";
    showPassphrase = false;
    revealedPassphrase = null;
    editingPassphrase = false;
    passphraseError = false;
    const host = device.windowsNative ? "" : peers.find((p) => p.platform === "windows")?.deviceId;
    draft = newRepository(kind, host);
    cloudEncrypt = true;
    if (!saved && !source && (kind !== "hub" || host === "")) void generateKey();
  }

  function buildCloudInput(): CloudConfigureInput {
    return {
      enabled: true,
      backend,
      encrypt: cloudKind === "hub" || cloudEncrypt,
      autoSyncOnLaunch: cloudSync.status?.autoSyncOnLaunch ?? true,
      autoSyncOnExit: cloudSync.status?.autoSyncOnExit ?? true,
      ...repositorySecrets(backend, device.windowsNative, davPass, s3SecretKey),
      passphrase: cloudEncrypt ? enteredPassphrase() : null,
      reusePassphraseFrom: cloudEncrypt && reuse ? reuse.slot : null,
      clearPassphrase: !cloudEncrypt,
    };
  }

  async function saveCloudSettings() {
    if (busy || unavailable) return;
    error = notice = "";
    if (cloudEncrypt && !cloudPassphrase.trim() && !passphraseLocked) {
      passphraseError = true;
      await tick();
      revealControl(passphraseField);
      return;
    }
    passphraseError = false;
    const input = buildCloudInput();
    busy = true;
    try {
      if (primary) await configureCloud(input);
      else await configureRepository(id, input);
      davPass = s3SecretKey = cloudPassphrase = "";
      revealedPassphrase = null;
      done = true;
      notice = t("已保存仓库配置");
      await cloudSync.configurationSaved(true);
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function generateKey() {
    error = "";
    notice = "";
    const current = draft;
    const before = cloudPassphrase;
    try {
      const generated = await generateCloudPassphrase();
      if (!mounted || done || current !== draft || before !== cloudPassphrase || !canGeneratePassphrase) return;
      cloudPassphrase = generated;
      passphraseError = false;
      showPassphrase = false;
      revealedPassphrase = null;
      notice = t("已生成口令，可直接发送给已配对设备。");
    } catch (e) {
      error = String(e);
    }
  }

  async function togglePassphraseView() {
    error = "";
    if (cloudPassphrase.length > 0) {
      showPassphrase = !showPassphrase;
      return;
    }
    if (revealedPassphrase !== null) {
      revealedPassphrase = null;
      return;
    }
    if (!passphraseLocked) return;
    try {
      const current = draft;
      const key = await exportCloudPassphrase(passphraseId);
      if (mounted && key && current === draft && passphraseLocked && !done && cloudEncrypt) {
        revealedPassphrase = key;
      }
    } catch (e) {
      error = String(e);
    }
  }

  function enteredPassphrase() {
    return cloudPassphrase.trim() ? cloudPassphrase : null;
  }

  async function copyPassphrase() {
    error = "";
    notice = "";
    try {
      const text =
        enteredPassphrase() ||
        revealedPassphrase ||
        (passphraseLocked ? await exportCloudPassphrase(passphraseId) : null);
      if (!mounted || !text) return;
      await navigator.clipboard.writeText(text);
      notice = t("已复制加密口令");
    } catch {
      error = t("无法写入剪贴板，请手动复制");
    }
  }

  async function testCloud() {
    if (busy || unavailable || saved?.paused || cloudSync.probing || cloudSync.retrying) return;
    busy = true;
    testingCloud = true;
    error = "";
    notice = "";
    try {
      const res = primary
        ? await testCloudConnection(buildCloudInput())
        : await testRepository(id, buildCloudInput());
      if (!res.repoExisted) {
        notice = t("连接成功 · 尚未初始化同步仓库（保存后首次同步将创建）");
      } else if (res.repoEncrypted) {
        notice = t("连接成功 · 端到端加密仓库（{0} 台设备）", res.deviceCount);
      } else {
        notice = t("连接成功 · 未加密仓库（{0} 台设备）", res.deviceCount);
      }
    } catch (e) {
      error = String(e);
    } finally {
      testingCloud = false;
      busy = false;
    }
  }
</script>

<CloudPanel {title} {busy} {error} {notice} {done} {onclose}
  focus={hubPeer !== undefined ? "#cloud-e2ee-passphrase" : "input:enabled, select:enabled, button:enabled"}>
  <div class="row cloud-service">
    <span class="t">{primary ? t("主仓库") : t("附加仓库")}</span>
    <SelectFace>
      <select class="field" aria-label={t("仓库类型")} value={cloudKind}
        disabled={targetFixed || busy} onchange={(e) => pickService(e.currentTarget.value as RepositoryKind)}>
        <option value="hub">{t("Hitode 托管设备")}</option>
        <option value="smb">SMB / NAS</option>
        <option value="webDav">WebDAV</option>
        <option value="r2">Cloudflare R2</option>
        <option value="s3">{t("S3 兼容")}</option>
        <option value="directory">{t("本地文件夹")}</option>
      </select>
    </SelectFace>
  </div>
  {#if !primary}
    <p class="meta">{t("附加仓库会同步所有允许的存档和已选附加内容，沿用主仓库的自动同步设置。各仓库可使用不同口令。")}</p>
  {/if}
  {#if saved?.plaintextCredentials && (saved.hasPassword || saved.hasSecretKey || saved.hasPassphrase)}
    <p class="alert">{t("本机凭据当前以明文保存在应用私有目录中。")}</p>
  {/if}
  <RepositoryFields
    {id} bind:draft bind:password={davPass} bind:secret={s3SecretKey}
    saved={sameSavedCloudBackend ? saved : null}
    {peers}
    fixed={targetFixed}
    {busy}
    onerror={(message) => (error = message)}
  />
  <div class="row compact">
    {#if cloudEncrypt}
      <span class="t two">
        <span>{t("端到端加密")}</span>
        <span class="meta">{t("忘记口令将无法恢复仓库中的存档")}</span>
      </span>
    {:else}
      <span class="t">{t("端到端加密")}</span>
    {/if}
    {#if cloudKind === "hub"}
      <span class="meta">{t("始终启用")}</span>
    {:else}
      <SettingsSwitch
        touch={device.touch}
        label={t("端到端加密")}
        disabled={busy}
        checked={cloudEncrypt}
        onchange={(v) => { cloudEncrypt = v; passphraseError = showPassphrase = false; revealedPassphrase = null; }}
      />
    {/if}
  </div>

  {#if cloudEncrypt}
    {#if reuse}
      <p class="hint">{t("沿用「{0}」的加密口令，无需重复记录。", reuse.label)}</p>
    {/if}
    <div class="form-row">
      <div class="field-head">
        <label class="meta" for="cloud-e2ee-passphrase">{t("加密口令")}</label>
        <div class="field-links">
          {#if passphraseLocked}
            <button class="quiet" disabled={busy} type="button" onclick={() => void togglePassphraseView()}>
              {revealedPassphrase ? t("隐藏") : t("查看")}
            </button>
            <button class="quiet" disabled={busy} type="button" onclick={() => void copyPassphrase()}>
              {t("复制")}
            </button>
            <button
              class="quiet" disabled={busy}
              type="button"
              onclick={() => {
                editingPassphrase = true;
                revealedPassphrase = null;
                cloudPassphrase = "";
                showPassphrase = false;
                if (source && cloudKind !== "hub") void generateKey();
              }}
            >
              {reuse ? t("改用独立口令") : t("重新输入")}
            </button>
          {:else}
            {#if canGeneratePassphrase}
              <button class="quiet" disabled={busy} type="button" onclick={() => void generateKey()}>
                {t("随机生成")}
              </button>
            {/if}
            {#if cloudPassphrase.length > 0}
              <button class="quiet" disabled={busy} type="button" onclick={() => void togglePassphraseView()}>
                {showPassphrase ? t("隐藏") : t("查看")}
              </button>
              <button class="quiet" disabled={busy} type="button" onclick={() => void copyPassphrase()}>
                {t("复制")}
              </button>
            {/if}
            {#if editingPassphrase && (source || (saved?.hasPassphrase && sameSavedCloudBackend))}
              <button
                class="quiet" disabled={busy}
                type="button"
                onclick={() => {
                  editingPassphrase = false;
                  cloudPassphrase = "";
                  showPassphrase = false;
                }}
              >
                {t("保留已保存的口令")}
              </button>
            {/if}
          {/if}
        </div>
      </div>
      {#if passphraseLocked}
        <div class="saved-key" class:mono={Boolean(revealedPassphrase)} class:muted={!revealedPassphrase}>
          {revealedPassphrase ?? t("已保存")}
        </div>
      {:else}
        <input
          id="cloud-e2ee-passphrase"
          disabled={busy}
          bind:this={passphraseField}
          aria-invalid={passphraseError}
          aria-describedby={passphraseError ? "cloud-key-error" : undefined}
          oninput={() => (passphraseError = false)}
          name="hitode-e2ee-passphrase"
          class="field"
          class:mono={showPassphrase}
          type={showPassphrase ? "text" : "password"}
          autocomplete="new-password"
          placeholder={
            sameSavedCloudBackend && saved?.knownRepoId
              ? t("输入该仓库原有的加密口令")
              : t("输入或随机生成加密口令")
          }
          bind:value={cloudPassphrase}
        />
        {#if passphraseError}
          <p class="alert" id="cloud-key-error" role="alert">{t("开启端到端加密前，请输入加密口令")}</p>
        {/if}
      {/if}
    </div>
  {/if}

  {#snippet actions()}
    <button class="primary" disabled={busy || unavailable} onclick={() => void saveCloudSettings()}>
      {t("保存配置")}
    </button>
    <button class="quiet" disabled={busy || unavailable || saved?.paused || cloudSync.probing || cloudSync.retrying} onclick={() => void testCloud()}>
      {testingCloud ? t("正在测试…") : t("测试连接")}
    </button>
  {/snippet}
</CloudPanel>

<style>
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
    padding: 8px 0;
    box-sizing: border-box;
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .cloud-service { flex-wrap: wrap; }
  .cloud-service select { width: auto; max-width: 100%; }
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  .form-row {
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }
  .row.compact {
    min-height: 46px;
    padding: 4px 0;
  }
  .field { width: 100%; }
  .field-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: var(--inline-gap);
  }
  .field-links {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
  }
  .saved-key {
    min-height: var(--action-height);
    padding: 8px 10px;
    border-radius: var(--radius-control);
    background: var(--field);
    color: var(--fg);
    font-size: 13px;
    letter-spacing: 0.04em;
    user-select: all;
    white-space: pre-wrap;
    word-break: break-all;
    box-sizing: border-box;
    display: flex;
    align-items: center;
  }
  .saved-key.muted {
    color: var(--fg3);
    letter-spacing: normal;
    user-select: none;
  }
  .alert {
    color: var(--danger);
  }
  .hint {
    margin: 10px 0 0;
    font-size: 13px;
    line-height: 1.5;
    color: var(--fg3);
  }
</style>
