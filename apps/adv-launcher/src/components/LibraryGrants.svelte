<script lang="ts">
  import Icon from "./Icon.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import { expand } from "../lib/transitions";
  import { onMount } from "svelte";
  import { call } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { networkError } from "../lib/network.svelte";
  import {
    VisibleChecks, assessment, gameAccess, readinessIssue, shareErrorKey, supported,
    type Access, type Permissions, type Readiness,
  } from "../lib/sharing";

  let { peer, name, online = false, revision = 0 }: {
    peer: string; name: string; online?: boolean; revision?: number;
  } = $props();
  let permissions = $state.raw<Permissions>({ fullLibrary: false, grants: [], excluded: [] });
  const excluded = $derived(new Set(permissions.excluded));
  let open = $state(false);
  let loading = $state(false);
  let busy = $state(false);
  let error = $state("");
  let query = $state("");
  let checks = $state<Record<string, Readiness | null>>({});
  let checkErrors = $state<Record<string, string>>({});
  let failed = $state(false);
  let queue: VisibleChecks;
  let observer: IntersectionObserver | undefined;
  let session = 0;
  const byGame = $derived(new Map(permissions.grants.map(g => [g.gameId, g])));
  const matches = $derived.by(() => {
    const text = query.trim().toLowerCase();
    return library.games.filter(g => !g.setup && g.title.toLowerCase().includes(text));
  });

  function localError(cause: unknown): string {
    const key = shareErrorKey(cause);
    return key ? t(key) : networkError(cause);
  }

  onMount(() => {
    void load();
  });

  $effect(() => {
    if (revision > 0) void load();
  });

  async function toggle(retry = false) {
    open = retry || !open;
    observer?.disconnect();
    observer = undefined;
    const current = ++session;
    if (!open) return;
    failed = false;
    queue = new VisibleChecks(id => check(id, current));
    await load();
  }

  async function load() {
    loading = true;
    error = "";
    checks = {};
    checkErrors = {};
    try {
      permissions = await call<Permissions>("library_grants", { peer }, permissions);
    } catch (e) {
      failed = true;
      error = localError(e);
    } finally {
      loading = false;
    }
  }

  async function shareAll(enabled: boolean) {
    busy = true;
    error = "";
    try {
      permissions = await call("library_share_all", { peer, enabled }, permissions);
    } catch (e) {
      error = localError(e);
    } finally {
      busy = false;
    }
  }

  async function set(gameId: string, access: Access | null, offer = false) {
    busy = true;
    error = "";
    try {
      permissions = await call("library_share", { peer, gameId, access, offer }, permissions);
    } catch (e) {
      error = localError(e);
    } finally {
      busy = false;
    }
  }

  async function check(gameId: string, current = session) {
    if (current !== session) return;
    delete checks[gameId];
    delete checkErrors[gameId];
    try {
      const result = await call<Readiness>("library_readiness", { gameId },
        { machine: "x86", codepage: 932, disc: false, registry: false, opengl: false });
      if (current === session) checks[gameId] = result;
    } catch (e) {
      if (current === session) {
        checks[gameId] = null;
        checkErrors[gameId] = String(e);
      }
    }
  }

  function watch(node: HTMLElement, gameId: string) {
    const current = queue;
    observer ??= new IntersectionObserver(entries => {
      for (const entry of entries) {
        const row = entry.target as HTMLElement;
        if (row.dataset.game) current.visible(row.dataset.game, entry.isIntersecting);
      }
    }, { rootMargin: "80px" });
    const watching = observer;
    watching.observe(node);
    return { destroy() {
      current.visible(gameId, false);
      watching.unobserve(node);
    } };
  }
</script>

<div class="grant">
  <button class="sync-disclosure" aria-expanded={open} disabled={loading || busy} onclick={() => toggle()}>
    {permissions.fullLibrary ? t("向 {0} 默认共享兼容游戏", name) : t("向 {0} 共享游戏", name)} <Icon name="chevron-down" size={14} />
  </button>
  {#if open}
    {#if !loading && !failed}
      <div class="default-row">
        <span>{t("默认共享兼容游戏")}</span>
        <SettingsSwitch
          touch={device.touch}
          label={t("向 {0} 默认共享兼容游戏", name)}
          checked={permissions.fullLibrary}
          disabled={busy}
          onchange={(enabled) => void shareAll(enabled)}
        />
      </div>
    {/if}
    <div class="field input-wrap">
      <input type="search" bind:value={query} placeholder={t("搜索游戏")} aria-label={t("搜索游戏")} />
    </div>
    {#if error}<p role="alert">{error}</p>{/if}
    {#if loading}
      <progress aria-label={t("正在检查…")}></progress>
    {:else if failed}
      <button class="quiet" onclick={() => toggle(true)}>{t("重试")}</button>
    {:else}
      <div class="list" transition:expand>
        {#each matches as game (game.id)}
          {@const rule = byGame.get(game.id)}
          {@const info = checks[game.id]}
          {@const err = checkErrors[game.id]}
          {@const ready = !!info && supported(info)}
          {@const issue = readinessIssue(info, err)}
          {@const access = gameAccess(rule, permissions.fullLibrary && !excluded.has(game.id), ready)}
          {@const shared = access === "download" || access === "play"}
          {@const offered = !!rule?.offered}
          {@const advisory = ready && (info.opengl || info.disc || info.registry) ? t(assessment(info)) : ""}
          <div class="entry row-acts" data-game={game.id} use:watch={game.id}>
            <div class="title">
              <strong>{game.title}</strong>
              {#if info === undefined}
                <p>{t("正在检查…")}</p>
              {:else if issue}
                <p>{t(issue)}</p>
              {:else if offered}
                <p class="accent">{online ? t("等待对方接收") : t("已发送 · 对方上线后可见")}</p>
              {:else if advisory}
                <p>{advisory}</p>
              {/if}
            </div>
            {#if info === null}
              <button class="quiet" disabled={busy} onclick={() => void check(game.id)}>{t("重试")}</button>
            {:else if ready}
              {#if offered}
                <button class="quiet" disabled={busy} onclick={() => void set(game.id, "download", false)}>
                  {t("撤回发送")}
                </button>
              {:else}
                <button class="quiet" disabled={busy} onclick={() => void set(game.id, "download", true)}>
                  {t("发送")}
                </button>
              {/if}
              <SettingsSwitch
                touch={device.touch}
                label={t("共享 {0}", game.title)}
                checked={shared}
                disabled={busy}
                onchange={(enabled) => void set(game.id, enabled ? "download" : null, false)}
              />
            {/if}
          </div>
        {:else}
          <p>{t("没有匹配的游戏")}</p>
        {/each}
      </div>
    {/if}
  {/if}
</div>

<style>
  .grant { padding: 0 0 12px; }
  .grant p { margin: 4px 0 0; font-size: var(--text-caption); color: var(--fg3); overflow-wrap: anywhere; }
  .grant p.accent { color: var(--accent); }
  .grant p[role="alert"] { color: var(--danger); }
  .grant button:not(.sync-disclosure) {
    min-height: var(--action-height);
    height: auto;
    padding: var(--label-gap) var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: normal;
    overflow-wrap: anywhere;
  }
  .default-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--inline-gap);
    min-height: var(--row-height-sm);
    font-size: var(--text-body);
    color: var(--fg);
  }
  .row-acts { display: flex; flex-wrap: wrap; align-items: center; gap: var(--inline-gap); }
  .list { max-height: min(48vh, 480px); overflow: auto; }
  .entry { padding: var(--form-gap) 0; border-bottom: 1px solid var(--line); }
  .title { flex: 1 1 135px; min-width: 0; overflow-wrap: anywhere; font-size: var(--text-lead); }
  .field { margin-block: var(--inline-gap); }
</style>
