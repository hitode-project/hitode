<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { explainJit, jit } from "../lib/jit.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  const status = $derived(jit.status);
</script>

{#snippet exportWireGuard()}
  <button class="link" disabled={jit.busy || jit.exporting} onclick={() => jit.exportWireGuard()}>{t("导出 WireGuard 配置")}</button>
{/snippet}

{#if status}
  <div class="jit">
    {#if jit.memoryMissing}
      <div class="row head">
        <span class="t">
          <span>{t("内存扩展")}</span>
          <span class="note" role="status">{t("未开启")}</span>
        </span>
      </div>
      <p class="advice">{explainJit("memoryLimitMissing")}</p>
    {/if}
    <div class="row head">
      <span class="t">
        <span>{t("JIT 加速")}</span>
        <span class="note" class:ok={status.ready} role="status">{jit.signingUnsupported ? t("当前签名不支持 JIT") : jit.note}</span>
      </span>
      {#if !status.ready && status.debuggable && !status.externalOnly}
        <button class="secondary" disabled={jit.busy || !status.pairingFile} onclick={() => jit.enable()}>{t("启用 JIT")}</button>
      {/if}
    </div>

    {#if jit.signingUnsupported}
      <p class="advice">{jit.note}</p>
    {:else if !status.ready}
      <p class="advice">{t("强烈建议启用 JIT。未启用时游戏以解释模式运行，速度会慢很多。")}</p>
      {#if !status.externalOnly}
        <ol class="steps">
          <li class:done={status.pairingFile}>
            <span class="mark" aria-hidden="true">{status.pairingFile ? "✓" : "1"}</span>
            <span class="what">{status.pairingFile ? t("配对文件已导入") : t("导入 StikDebug 的配对文件 pairingFile.plist")}</span>
            <button class="link" disabled={jit.busy} onclick={() => jit.importPairing()}>{status.pairingFile ? t("更换") : t("导入")}</button>
          </li>
          <li class:done={status.ddi === true}>
            <span class="mark" aria-hidden="true">{status.ddi ? "✓" : "2"}</span>
            <span class="what">
              {status.ddi === null
                ? t("开发者镜像：检查中…")
                : status.ddi
                  ? t("开发者镜像已下载")
                  : t("下载开发者镜像（约 16 MB，启用时也会自动下载）")}
            </span>
            {#if status.ddi === false}
              <button class="link" disabled={jit.busy} onclick={() => jit.downloadDdi()}>{t("下载")}</button>
            {/if}
          </li>
          <li>
            <span class="mark" aria-hidden="true">3</span>
            <span class="what">{t("打开本地回环 VPN（如 WireGuard）")}</span>
            {@render exportWireGuard()}
          </li>
        </ol>
        {#if status.liveContainer}
          <p class="advice">{t("在 LiveContainer 中需要用 iloader 安装“LiveContainer + SideStore（每夜构建版）”，并长按 Hitode → 设置，打开“启用应用辅助进程”。也可以改用 StikDebug：在 LiveContainer 的“设置”页把“JIT启用工具”选为 StikDebug，长按 Hitode → 设置，打开“带JIT启动”和“使用 LiveContainer 的包名”，再从 LiveContainer 启动 Hitode。")}</p>
        {/if}
      {/if}
    {/if}

    {#if status.ready && status.debuggable && !status.externalOnly}
      <div class="row">
        <span class="t">{t("本地回环 VPN")}</span>
        {@render exportWireGuard()}
      </div>
      {#if jit.requestError}<p class="advice" role="status">{jit.requestError}</p>{/if}
    {/if}
    {#if status.debuggable && status.pairingFile && !status.externalOnly}
      <div class="row">
        <span class="t">{t("打开启动器时自动启用 JIT")}</span>
        <SettingsSwitch touch label={t("打开启动器时自动启用 JIT")} checked={prefs.autoJit} onchange={(v) => setPref("autoJit", v)} />
      </div>
    {/if}
    <div class="row">
      <span class="t">
        <span>{t("JIT 提示")}</span>
        <span class="note">{t("未启用时在游戏库和启动前提醒")}</span>
      </span>
      <SettingsSwitch touch label={t("JIT 提示")} checked={!prefs.hideJitWarnings} onchange={(v) => setPref("hideJitWarnings", !v)} />
    </div>
  </div>
{/if}

<style>
  /* The settings page's row styles are scoped to it; these match them. */
  .jit {
    display: flex;
    flex-direction: column;
    border-bottom: 1px solid var(--line);
  }
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 56px;
  }
  .head {
    min-height: 60px;
  }
  .t {
    flex: 1 1 auto;
    padding: 8px 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
    font-size: 15px;
  }
  .note,
  .advice {
    font-size: 12px;
    line-height: 1.4;
    color: var(--fg3);
  }
  .note.ok {
    color: var(--accent);
  }
  .advice {
    margin: 0 0 8px;
  }
  .steps {
    list-style: none;
    margin: 0 0 8px;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .steps li {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 13px;
    line-height: 1.4;
  }
  .mark {
    flex: 0 0 auto;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    font-size: 11px;
    border: 1px solid var(--fg3);
    color: var(--fg3);
  }
  .done .mark {
    border-color: var(--accent);
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .what {
    flex: 1 1 auto;
    min-width: 0;
  }
  .link {
    flex: 0 0 auto;
    max-width: 48%;
    white-space: normal;
    background: none;
    border: none;
    padding: 4px 0;
    font-size: 13px;
    color: var(--accent);
  }
  .secondary {
    flex: 0 0 auto;
    height: 34px;
    padding: 0 14px;
    font-size: 13px;
  }
</style>
