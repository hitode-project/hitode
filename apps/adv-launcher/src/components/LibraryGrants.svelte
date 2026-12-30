<script lang="ts">
  import { expand } from "../lib/transitions";
  import SelectFace from "./SelectFace.svelte";
  import { onMount } from "svelte";
  import { call } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { networkError } from "../lib/network.svelte";
  import { VisibleChecks, assessment, supported, type Access, gameAccess, type Permissions, type Readiness } from "../lib/sharing";

  let { peer, name, initial }: {peer: string; name: string; initial?: string | undefined} = $props();
  let permissions = $state.raw<Permissions>({ fullLibrary: false, grants: [], excluded: [] });
  const excluded = $derived(new Set(permissions.excluded));
  let open = $state(false);
  let loading = $state(false);
  let busy = $state(false);
  let error = $state("");
  let query = $state("");
  let checks = $state<Record<string, Readiness | null>>({});
  let failed = $state(false);
  let queue: VisibleChecks;
  let observer: IntersectionObserver | undefined;
  let session = 0;
  const byGame = $derived(new Map(permissions.grants.map(g => [g.gameId, g])));
  const matches = $derived.by(() => {
    const text = query.trim().toLowerCase();
    const rows = library.games.filter(g => !g.setup && g.title.toLowerCase().includes(text));
    const index = rows.findIndex(game => game.id === initial);
    if (index > 0) rows.unshift(...rows.splice(index, 1));
    return rows;
  });

  onMount(() => {
    const game = initial && library.get(initial);
    if (game) {
      query = game.title;
      void toggle();
    } else void load();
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
    try {
      permissions = await call<Permissions>("library_grants", { peer }, permissions);
    } catch (e) {
      failed = true;
      error = networkError(e);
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
      error = networkError(e);
    } finally {
      busy = false;
    }
  }

  async function set(gameId: string, access: Access | null, offer = false) {
    busy = true;
    error = "";
    try {
      // The host revalidates the program and the grant before every change.
      permissions = await call("library_share", { peer, gameId, access, offer }, permissions);
    } catch (e) {
      error = networkError(e);
    } finally {
      busy = false;
    }
  }

  async function check(gameId: string, current = session) {
    if (current !== session) return;
    delete checks[gameId];
    try {
      const result = await call<Readiness>("library_readiness", { gameId },
        { machine: "x86", codepage: 932, disc: false, registry: false, opengl: false });
      if (current === session) checks[gameId] = result;
    } catch {
      if (current === session) checks[gameId] = null;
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
  <button class="quiet" aria-expanded={open} disabled={loading || busy} onclick={() => toggle()}>
    {permissions.fullLibrary ? t("向 {0} 默认共享兼容游戏", name) : t("向 {0} 共享游戏", name)} {open ? "▴" : "▾"}
  </button>
  {#if open}
    <p>{t("授权仅适用于这台设备。按需游玩允许读取游戏文件，撤销共享不会删除对方已保存的副本。")}</p>
    {#if !loading && !failed}
      <div class="row-acts">
        {#if !permissions.fullLibrary}
          <button class="quiet" disabled={busy} onclick={() => shareAll(true)}>{t("共享全部兼容游戏")}</button>
        {/if}
        {#if permissions.fullLibrary || permissions.grants.length}
          <button class="quiet" disabled={busy} onclick={() => shareAll(false)}>{t("撤销全部共享")}</button>
        {/if}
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
          {@const incompatible = !info || !supported(info)}
          {@const access = gameAccess(rule, permissions.fullLibrary && !excluded.has(game.id), !incompatible)}
          <div class="entry row-acts" data-game={game.id} use:watch={game.id}>
            <div class="title">
              <strong>{game.title}</strong>
              {#if info}
                <p class:playable={!incompatible}>{info.machine || t("兼容性未知")} · {incompatible ? t("仅本机") : t("可玩")}</p>
                <p>{t(assessment(info))} {info.codepage ? "· CP" + info.codepage : ""}
                  {info.opengl ? "· OpenGL" : ""} {info.disc ? "· " + t("光盘") : ""} {info.registry ? "· .reg" : ""}</p>
              {:else}
                <p>{info === null ? t("检查失败，请稍后再试") : t("正在检查…")}</p>
              {/if}
              {#if rule?.offered}<p>{t("等待对方接收")}</p>{/if}
            </div>
            <button class="quiet" aria-label={t("重新检查 {0}", game.title)} disabled={busy || info === undefined}
              onclick={() => check(game.id)}>{info === null ? t("重试") : t("预检")}</button>
            <SelectFace>
              <select aria-label={t("共享权限 · {0}",game.title)} disabled={busy} value={access}
                onchange={event => {const v=event.currentTarget.value as Access | ""; event.currentTarget.value=access; void set(game.id,v || null);}}>
                <option value="">{t("不共享")}</option>
                <option value="browse">{t("仅浏览")}</option>
                <option value="play" disabled={incompatible}>{t("按需游玩")}</option>
                <option value="download" disabled={incompatible}>{t("允许离线下载")}</option>
              </select>
            </SelectFace>
            <button class="quiet" disabled={busy || !!rule?.offered || incompatible}
              onclick={() => set(game.id, "download", true)}>{t("发送并允许下载")}</button>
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
  .grant p { margin: 5px 0; font-size: var(--text-caption); color: var(--fg3); overflow-wrap: anywhere; }
  .grant p.playable { color: var(--ok); }
  .grant p[role="alert"] { color: var(--danger); }
  .grant button { min-height: var(--action-height); white-space: normal; overflow-wrap: anywhere; }
  .list { max-height: min(48vh, 480px); overflow: auto; }
  .entry { display: flex; flex-wrap: wrap; align-items: center; gap: var(--inline-gap); padding: var(--form-gap) 0; border-bottom: 1px solid var(--line); }
  .title { flex: 1 1 135px; overflow-wrap: anywhere; font-size: var(--text-lead); }
  select { border: 1px solid var(--line); border-radius: var(--radius-control); color: inherit; background: transparent; font: inherit; padding: 7px; }
  option { color: CanvasText; background: Canvas; }
  .field { margin-block: var(--inline-gap); }
</style>
