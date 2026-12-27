<script lang="ts">
  import { expand } from "../lib/transitions";
  import SelectFace from "./SelectFace.svelte";
  import { onMount } from "svelte";
  import { call } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { networkError } from "../lib/network.svelte";
  import { assessment, supported, type Access, type Grant, type Readiness } from "../lib/sharing";

  let { peer, name, initial }: {peer: string; name: string; initial?: string | undefined} = $props();
  let grants = $state<Grant[]>([]);
  let open = $state(false);
  let loading = $state(false);
  let busy = $state(false);
  let error = $state("");
  let query = $state("");
  let checks = $state<Record<string,Readiness>>({});
  const byGame = $derived(new Map(grants.map(g => [g.gameId, g])));
  const matches = $derived(library.games.filter(g => g.title.toLowerCase().includes(query.trim().toLowerCase())));

  onMount(() => {
    if (!initial) return;
    const game = library.get(initial);
    if (game) {
      query = game.title;
      void toggle();
    }
  });

  async function toggle() {
    open = !open;
    if (!open) return;
    loading = true;
    error = "";
    checks = {};
    try {
      grants = await call<Grant[]>("library_grants", { peer }, []);
    } catch (e) {
      error = networkError(e);
    } finally {
      loading = false;
    }
  }

  async function set(gameId: string, access: Access | null, offer = false) {
    busy = true;
    error = "";
    try {
      if (access && access !== "browse" && !supported(await inspect(gameId))) {
        return;
      }
      grants = await call("library_share", { peer, gameId, access, offer }, grants);
    } catch (e) {
      error = networkError(e);
    } finally {
      busy = false;
    }
  }

  async function inspect(gameId: string) {
    const result = await call<Readiness>("library_readiness", { gameId },
      {machine: "x86", codepage: 932, disc:false, registry:false, opengl:false});
    checks[gameId] = result;
    return result;
  }

  async function check(gameId: string) {
    busy = true;
    error = "";
    try {
      await inspect(gameId);
    } catch (e) {
      error = networkError(e);
    } finally {
      busy = false;
    }
  }
</script>

<div class="grant">
  <button class="quiet" aria-expanded={open} disabled={loading || busy} onclick={toggle}>
    {t("向 {0} 共享游戏", name)} {open ? "▴" : "▾"}
  </button>
  {#if open}
    <p>{t("授权仅适用于这台设备。按需游玩允许读取游戏文件，撤销共享不会删除对方已保存的副本。")}</p>
    <div class="field input-wrap">
      <input type="search" bind:value={query} placeholder={t("搜索游戏")} aria-label={t("搜索游戏")} />
    </div>
    {#if error}<p role="alert">{error}</p>{/if}
    {#if !loading}
      <div class="list" transition:expand>
        {#each matches as game (game.id)}
          {@const rule = byGame.get(game.id)}
          {@const info = checks[game.id]}
          {@const incompatible = !!info && !supported(info)}
          <div class="entry row-acts">
            <div class="title">
              <strong>{game.title}</strong>
              {#if info}
                <p>{t(assessment(info))} · {info.machine} {info.codepage ? "· CP" + info.codepage : ""}
                  {info.opengl ? "· OpenGL" : ""} {info.disc ? "· " + t("光盘") : ""} {info.registry ? "· .reg" : ""}</p>
                {#if incompatible}<p>{networkError("network_program_unsupported")}</p>{/if}
              {/if}
              {#if rule?.offered}<p>{t("等待对方接收")}</p>{/if}
            </div>
            <button class="quiet" disabled={busy} onclick={() => check(game.id)}>{t("预检")}</button>
            <SelectFace>
              <select aria-label={t("共享权限 · {0}",game.title)} disabled={busy} value={rule?.access ?? ""}
                onchange={event => {const v=event.currentTarget.value as Access | ""; event.currentTarget.value=rule?.access ?? ""; void set(game.id,v || null);}}>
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
  .list { max-height: min(48vh, 480px); overflow: auto; }
  .entry { display: flex; flex-wrap: wrap; align-items: center; gap: var(--inline-gap); padding: var(--form-gap) 0; border-bottom: 1px solid var(--line); }
  .title { flex: 1 1 135px; overflow-wrap: anywhere; font-size: var(--text-lead); }
  select { border: 1px solid var(--line); border-radius: 7px; color: inherit; background: transparent; font: inherit; padding: 7px; }
  option { color: CanvasText; background: Canvas; }
  .field { margin-block: var(--inline-gap); }
</style>
