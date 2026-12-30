<script lang="ts">
  import { onMount, tick } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import { syncPortable } from "../lib/portable-sync.svelte";
  import {
    acceptCloudOffer, cloudSync, declineCloudOffer, lanSync, previewCloudOffer,
    type IncomingCloudOfferView,
  } from "../lib/save-sync.svelte";
  import CloudPanel from "./CloudPanel.svelte";

  let { busy = $bindable() }: { busy: boolean } = $props();
  let preview = $state.raw<IncomingCloudOfferView | null>(null);
  let opener: HTMLButtonElement | undefined;
  let result = $state<HTMLElement>();
  let status = $state("");
  let error = $state("");

  onMount(() => {
    const peer = nav.visit.cloudOffer;
    if (peer) {
      delete nav.visit.cloudOffer;
      void review(peer);
    }
  });

  async function review(id: string, button?: HTMLButtonElement) {
    if (busy) return;
    opener = button;
    error = status = "";
    busy = true;
    try {
      preview = await previewCloudOffer(id);
      if (!preview) {
        error = t("此请求已失效，请让对方重新发送。");
        void lanSync.probe(true);
      }
    } catch {
      error = t("无法读取仓库配置，请检查连接后重试。");
    } finally {
      busy = false;
    }
  }

  async function close() {
    preview = null;
    await tick();
    revealControl(opener?.isConnected ? opener : result);
  }

  async function resolve(action: "decline" | "add" | "replace") {
    if (!preview || busy) return;
    const id = preview.senderDeviceId;
    busy = true;
    error = "";
    try {
      if (action === "decline") {
        await declineCloudOffer(id);
        status = t("已拒绝接收");
      } else {
        const outcome = await acceptCloudOffer(id, action === "replace");
        status = t("新增 {0} 个仓库，更新 {1} 个，跳过 {2} 个", outcome.importedCount, outcome.updatedCount, outcome.skippedCount);
        void syncPortable().then(result => {
          if (result?.errors.length) error = t("游戏库同步失败，请稍后重试。");
        }).catch(() => error = t("游戏库同步失败，请稍后重试。"));
      }
      const presence = lanSync.presence[id];
      if (presence) presence.cloudOffer = false;
    } catch {
      error = t("无法完成操作，请检查连接和设备存储后重新查看请求。");
    } finally {
      busy = false;
      void lanSync.probe(true);
      await close();
    }
  }
</script>

{#each lanSync.cloudOffers as peer (peer.deviceId)}
  <div class="offer">
    <span role="status">{t("来自「{0}」的存档仓库配置与密钥等待接收", peer.deviceName)}</span>
    <button class="secondary" disabled={busy || !!preview} onclick={e => review(peer.deviceId, e.currentTarget)}>
      {t("查看并接收…")}
    </button>
  </div>
{/each}
{#if preview}
  <CloudPanel title={t("接收存档仓库配置与密钥")} focus=".sender" {busy} notice="" error="" done={false} onclose={close}>
    <div class="sender" tabindex="-1">
      <strong>{preview.senderDeviceName}</strong> · {t("指纹")} <bdi>{preview.senderFingerprint}</bdi>
    </div>
    {#each preview.repositories as repo}
      <div>
        <strong>{repo.kind === "hub" ? t("Hitode 托管仓库") : repo.kind === "webDav" ? "WebDAV" : repo.kind === "s3" ? "S3" : "SMB"}</strong>
        <bdi>{repo.kind === "hub" ? preview.senderDeviceName : repo.endpoint}{repo.bucketOrShare ? "/" + repo.bucketOrShare : ""}</bdi>
        · {repo.encrypted ? t("已加密") : t("未加密")}
        {#if repo.alreadyConfigured} · {t("已配置")}{/if}
      </div>
    {/each}
    {#snippet actions()}
      <button class="primary" disabled={busy} onclick={() => resolve("add")}>{t("接收并保存")}</button>
      {#if cloudSync.enabled}
        <button class="secondary" disabled={busy} onclick={() => resolve("replace")}>{t("替换主仓库")}</button>
      {/if}
      <button class="quiet" disabled={busy} onclick={() => resolve("decline")}>{t("拒绝")}</button>
    {/snippet}
  </CloudPanel>
{/if}
{#if error || status}
  <div tabindex="-1" bind:this={result}>
    {#if status}<p role="status">{status}</p>{/if}
    {#if error}<p role="alert">{error}</p>{/if}
  </div>
{/if}

<style>
  .offer { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; padding: 12px 14px; background: var(--field); border-radius: var(--radius-control); }
  .offer span { flex: 1 1 180px; line-height: 1.4; }
  .offer button { min-height: var(--action-height); height: auto; padding: 5px var(--action-padding); font-size: var(--action-size); white-space: normal; }
  div { overflow-wrap: anywhere; font-size: var(--text-lead); line-height: 1.45; }
  [role="alert"] { color: var(--danger); }
</style>
