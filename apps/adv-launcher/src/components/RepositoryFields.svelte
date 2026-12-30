<script lang="ts">
  import SecretField from "./SecretField.svelte";
  import SelectFace from "./SelectFace.svelte";
  import { call } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { RepositoryDraft } from "../lib/repository";
  import { exportCloudCredential, type CloudStatusView, type TrustedPeer } from "../lib/save-sync.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  let {
    draft = $bindable(), password = $bindable(), secret = $bindable(),
    id, saved, peers, fixed, busy, onerror,
  }: {
    id: string | null;
    draft: RepositoryDraft;
    password: string;
    secret: string;
    saved: CloudStatusView | null;
    peers: TrustedPeer[];
    fixed: boolean;
    busy: boolean;
    onerror: (error: string) => void;
  } = $props();

  const hosts = $derived(peers.filter((peer) => peer.platform === "windows"));
  let choosing = $state(false);

  // Mobile library import can copy a picked tree. A repository needs a
  // persistent, writable location, so only use the desktop path picker.
  async function chooseFolder() {
    const current = draft;
    choosing = true;
    try {
      const path = await call<string | null>("library_pick_folder", {}, null);
      if (path && current === draft && draft.kind === "directory") draft.path = path;
    } catch (e) {
      onerror(String(e));
    } finally {
      choosing = false;
    }
  }
</script>

<fieldset disabled={busy || fixed} class="fields">
  {#if draft.kind === "hub"}
    <label>
      {t("托管设备")}
      <SelectFace>
        <select disabled={busy || fixed} bind:value={draft.peer}>
          {#if device.windowsNative}
            <option value="">{t("本机")}</option>
          {:else}
            <option value="" disabled>{t("选择…")}</option>
          {/if}
          {#if draft.peer && !hosts.some((host) => host.deviceId === draft.peer)}
            <option value={draft.peer} disabled>{t("设备未配对")}</option>
          {/if}
          {#each hosts as host (host.deviceId)}
            <option value={host.deviceId}>{host.deviceName} · {host.fingerprint}</option>
          {/each}
        </select>
      </SelectFace>
    </label>
    {#if !draft.peer && device.windowsNative}
      <p>{t("启用后，可直接向已配对设备发送仓库配置。")}</p>
    {:else}
      <p>{t("在 Windows 电脑的已配对设备中点击「发送仓库配置…」，即可免输口令。也可在这里输入电脑上的仓库口令。")}</p>
    {/if}
  {:else if draft.kind === "directory"}
    <label>
      {t("本地文件夹")}
      <input class="field" type="text" spellcheck="false" bind:value={draft.path} placeholder={t("文件夹的绝对路径")} />
    </label>
    {#if device.platform === "android" || device.platform === "ios"}
      <p>{t("请输入应用可持续读写的目录路径。")}</p>
    {:else if !fixed}
      <button class="secondary" type="button" disabled={choosing} onclick={() => void chooseFolder()}>{t("选择…")}</button>
    {/if}
  {:else if draft.kind === "smb"}
    <div class="grid">
      <label>
        {t("服务器地址")}
        <input class="field" type="text" spellcheck="false" placeholder="nas.local" bind:value={draft.server} />
      </label>
      <label>
        {t("共享文件夹名称")}
        <input class="field" type="text" spellcheck="false" bind:value={draft.share} />
      </label>
    </div>
    <label>
      {t("共享内的子目录（可选）")}
      <input class="field" type="text" spellcheck="false" placeholder="Hitode/Saves" bind:value={draft.folder} />
    </label>
    {#if device.windowsNative}
      <p>{t("使用 Windows 当前登录的账号访问共享文件夹。")}</p>
    {:else}
      <label>{t("用户名")}<input class="field" type="text" autocomplete="username" bind:value={draft.username} /></label>
    {/if}
  {:else if draft.kind === "webDav"}
    <label>
      {t("WebDAV 地址")}
      <input class="field" type="url" placeholder="https://dav.example.com/hitode/" bind:value={draft.url} />
    </label>
    <label>{t("用户名")}<input class="field" type="text" autocomplete="username" bind:value={draft.username} /></label>
  {:else if draft.kind === "s3" || draft.kind === "r2"}
    {#if draft.kind === "r2"}
      <label>
        Cloudflare Account ID
        <input class="field" type="text" spellcheck="false" bind:value={draft.account} />
      </label>
      <p>{t("R2 使用自动区域和路径风格地址。自定义地址请选择 S3 兼容。")}</p>
    {:else}
      <label>
        {t("Endpoint 地址")}
        <input class="field" type="url" placeholder="https://s3.example.com" bind:value={draft.endpoint} />
      </label>
    {/if}
    <div class="grid">
      <label>
        Bucket
        <input class="field" type="text" spellcheck="false" placeholder="hitode-saves" bind:value={draft.bucket} />
      </label>
      {#if draft.kind === "s3"}
        <label>Region<input class="field" type="text" placeholder="auto" bind:value={draft.region} /></label>
      {/if}
    </div>
    <label>
      {t("目录前缀（可选）")}
      <input class="field" type="text" spellcheck="false" placeholder="saves" bind:value={draft.prefix} />
    </label>
    <label>Access Key ID<input class="field" type="text" spellcheck="false" bind:value={draft.accessKeyId} /></label>
    {#if draft.kind === "s3"}
      <div class="option">
        {t("路径风格地址（Path-Style）")}
        <SettingsSwitch
          touch={device.touch}
          label={t("路径风格地址（Path-Style）")}
          checked={draft.forcePathStyle ?? true}
          onchange={(v) => { if (draft.kind === "s3") draft.forcePathStyle = v; }}
        />
      </div>
    {/if}
  {/if}
  {#if draft.kind === "s3" || draft.kind === "webDav"}
    <div class="option">
      {t("允许非 HTTPS 连接")}
      <SettingsSwitch
        touch={device.touch}
        label={t("允许非 HTTPS 连接")}
        checked={!!draft.allowInsecureHttp}
        onchange={(v) => {
          if (draft.kind === "s3" || draft.kind === "webDav") draft.allowInsecureHttp = v;
        }}
      />
    </div>
  {/if}
</fieldset>

{#key draft.kind + Boolean(saved)}
  {#if draft.kind === "webDav" || (draft.kind === "smb" && (!device.windowsNative || saved?.hasPassword))}
    <SecretField label={t("密码或应用专用密码")} bind:value={password} {busy} {onerror}
      readonly={draft.kind === "smb" && device.windowsNative}
      read={saved?.hasPassword ? () => exportCloudCredential(id, "password") : undefined} />
  {:else if draft.kind === "s3" || draft.kind === "r2"}
    <SecretField label="Secret Access Key" bind:value={secret} {busy} {onerror}
      read={saved?.hasSecretKey ? () => exportCloudCredential(id, "secretKey") : undefined} />
  {/if}
{/key}

<style>
  .fields, label {
    display: flex;
    flex-direction: column;
    gap: var(--form-gap);
    min-width: 0;
    padding: 0;
    margin: 0;
    border: 0;
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 210px), 1fr));
    gap: var(--form-gap);
  }
  label, p { font-size: var(--text-caption); color: var(--fg3); gap: var(--label-gap); margin: 0; }
  p { line-height: 1.5; }
  select, input { width: 100%; min-width: 0; }
  button { align-self: flex-start; }
  .option {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    min-height: 42px;
    font-size: var(--text-lead);
  }
</style>
