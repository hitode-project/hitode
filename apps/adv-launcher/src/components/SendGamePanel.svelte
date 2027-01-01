<script lang="ts">
  import { onMount } from "svelte";
  import { call } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { networkError } from "../lib/network.svelte";
  import { formatPlatform, lanSync, type TrustedPeer } from "../lib/save-sync.svelte";
  import {
    assessment, readinessIssue, shareErrorKey, supported, type Permissions, type Readiness,
  } from "../lib/sharing";
  import CloudPanel from "./CloudPanel.svelte";

  let { gameId, peers, onchanged, onclose }: {
    gameId: string;
    peers: TrustedPeer[];
    onchanged?: () => void;
    onclose: () => void;
  } = $props();

  const game = $derived(library.get(gameId));
  let checking = $state(true);
  let check = $state<Readiness | null>(null);
  let checkError = $state("");
  let busyPeer = $state("");
  let error = $state("");
  let byPeer = $state<Record<string, Permissions>>({});

  const issue = $derived(readinessIssue(check, checkError));
  const canSend = $derived(!!check && supported(check) && !checkError);
  const advisory = $derived(
    check && supported(check) && (check.opengl || check.disc || check.registry) ? t(assessment(check)) : "",
  );

  function localError(cause: unknown): string {
    const key = shareErrorKey(cause);
    return key ? t(key) : networkError(cause);
  }

  async function inspect() {
    checking = true;
    check = null;
    checkError = "";
    error = "";
    try {
      check = await call<Readiness>("library_readiness", { gameId },
        { machine: "x86", codepage: 932, disc: false, registry: false, opengl: false });
    } catch (cause) {
      checkError = String(cause);
    } finally {
      checking = false;
    }
    const results = await Promise.all(peers.map(async (peer) => {
      try {
        const perm = await call<Permissions>("library_grants", { peer: peer.deviceId },
          { fullLibrary: false, grants: [], excluded: [] });
        return [peer.deviceId, perm] as const;
      } catch {
        return null;
      }
    }));
    const next: Record<string, Permissions> = {};
    for (const pair of results) {
      if (pair) next[pair[0]] = pair[1];
    }
    byPeer = next;
  }

  onMount(() => {
    void inspect();
  });

  async function toggleOffer(peerId: string, offered: boolean) {
    if (busyPeer) return;
    busyPeer = peerId;
    error = "";
    try {
      const updated = await call<Permissions>("library_share", {
        peer: peerId, gameId, access: "download", offer: offered,
      }, byPeer[peerId] ?? { fullLibrary: false, grants: [], excluded: [] });
      byPeer = { ...byPeer, [peerId]: updated };
      onchanged?.();
    } catch (cause) {
      error = localError(cause);
    } finally {
      busyPeer = "";
    }
  }
</script>

<CloudPanel
  title={game ? t("发送「{0}」", game.title) : t("发送到已配对设备")}
  focus="button"
  busy={!!busyPeer}
  {error}
  notice=""
  done={false}
  {onclose}
>
  {#if checking}
    <p class="hint">{t("正在检查…")}</p>
  {:else if issue}
    <p class="issue" role="status">{t(issue)}</p>
    {#if checkError}
      <div>
        <button class="quiet" type="button" onclick={() => void inspect()}>{t("重试")}</button>
      </div>
    {/if}
  {:else if peers.length === 0}
    <p class="hint">{t("没有可接收的已配对设备")}</p>
  {:else}
    {#if advisory}
      <p class="hint">{advisory}</p>
    {/if}
    <div class="peers">
      {#each peers as peer (peer.deviceId)}
        {@const online = lanSync.isOnline(peer.deviceId)}
        {@const rule = byPeer[peer.deviceId]?.grants.find(g => g.gameId === gameId)}
        {@const offered = !!rule?.offered}
        <div class="peer-row">
          <div class="peer-info">
            <span class="peer-name">
              <span class="dot" class:ok={online} aria-hidden="true"></span>
              <span class="ellipsis">{peer.deviceName}</span>
            </span>
            <span class="meta">
              {formatPlatform(peer.platform)} ·
              {#if offered}
                {online ? t("等待对方接收") : t("已发送 · 对方上线后可见")}
              {:else}
                {online ? t("在线") : t("离线，上线后可见")}
              {/if}
            </span>
          </div>
          {#if offered}
            <button
              class="quiet"
              type="button"
              disabled={!!busyPeer}
              onclick={() => void toggleOffer(peer.deviceId, false)}
            >
              {t("撤回发送")}
            </button>
          {:else}
            <button
              class={online ? "primary" : "secondary"}
              type="button"
              disabled={!!busyPeer || !canSend}
              onclick={() => void toggleOffer(peer.deviceId, true)}
            >
              {t("发送")}
            </button>
          {/if}
        </div>
      {/each}
    </div>
  {/if}

  {#snippet actions()}{/snippet}
</CloudPanel>

<style>
  .hint {
    margin: 0;
    font-size: var(--text-caption);
    color: var(--fg3);
    line-height: 1.5;
  }
  .issue {
    margin: 0;
    font-size: var(--text-body);
    color: var(--fg2);
    line-height: 1.5;
  }
  .peers {
    display: flex;
    flex-direction: column;
  }
  .peer-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: var(--inline-gap);
    padding: var(--form-gap) 0;
    border-bottom: 1px solid var(--line);
  }
  .peer-row:last-child {
    border-bottom: none;
  }
  .peer-info {
    flex: 1 1 10rem;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .peer-name {
    display: inline-flex;
    align-items: center;
    gap: var(--label-gap);
    min-width: 0;
    font-size: var(--text-lead);
    font-weight: 500;
    color: var(--fg);
  }
  .dot {
    flex: 0 0 auto;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--fg3);
  }
  .dot.ok {
    background: var(--ok);
  }
  .ellipsis {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .meta {
    font-size: var(--text-caption);
    color: var(--fg3);
    overflow-wrap: anywhere;
  }
  button {
    min-height: var(--action-height);
    height: auto;
    padding: var(--label-gap) var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: normal;
  }
</style>
