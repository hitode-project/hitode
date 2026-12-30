<script lang="ts">
  import { onMount, tick } from "svelte";
  import { libraryPickFolder } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { library, matchUnlinked, applyUnlinkedMatches, type UnlinkedMatch } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { revealControl } from "../lib/reduced-motion";
  import CloudPanel from "./CloudPanel.svelte";

  let { busy = $bindable() }: { busy: boolean } = $props();
  let matches = $state.raw<UnlinkedMatch[]>([]);
  let checked = $state<boolean[]>([]);
  let opener = $state<HTMLButtonElement>();
  let status = $state("");
  let error = $state("");
  const selected = $derived(matches.filter((_, index) => checked[index]));
  const available = $derived(library.games.some(game => game.offline === "unlinked"));

  onMount(() => {
    if (nav.visit.matchUnlinked) {
      delete nav.visit.matchUnlinked;
      revealControl(opener);
    }
  });

  async function scan() {
    busy = true;
    error = status = "";
    try {
      const root = await libraryPickFolder();
      if (!root) return;
      status = t("正在扫描…");
      matches = await matchUnlinked(root);
      checked = matches.map(match => match.confidence === "fingerprint");
      status = matches.length ? "" : t("未找到可关联的游戏。");
    } catch (e) {
      status = "";
      error = String(e);
    } finally {
      busy = false;
    }
  }

  async function close() {
    matches = [];
    await tick();
    revealControl(opener);
  }

  async function link() {
    busy = true;
    error = "";
    try {
      const count = await applyUnlinkedMatches(selected.map(({ gameId, folder, exe, codepage }) =>
        ({ gameId, folder, exe, codepage })));
      status = t("已关联 {0} 个游戏", count);
      await close();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

{#if available && !matches.length}
  <button class="secondary" bind:this={opener} disabled={busy} onclick={scan}>{t("扫描文件夹并关联游戏…")}</button>
{/if}
{#if status}<p role="status">{status}</p>{/if}
{#if matches.length}
  <CloudPanel title={t("扫描文件夹并关联游戏…")} focus="input" {busy} {error} notice="" done={false} onclose={close}>
    {#each matches as match, i}
      <label>
        <input type="checkbox" bind:checked={checked[i]} disabled={busy} />
        <span>{match.gameTitle} · {match.confidence === "fingerprint" ? t("指纹匹配") : match.confidence === "metadata" ? t("资料匹配") : t("标题匹配")}
          {#if match.confidence !== "fingerprint"}· {t("疑似匹配，请确认")}{/if}
          <bdi>{match.folder} · {match.exe}</bdi>
        </span>
      </label>
    {/each}
    {#snippet actions()}
      <button class="primary" disabled={busy || !selected.length} onclick={link}>{t("关联所选游戏（{0}）", selected.length)}</button>
    {/snippet}
  </CloudPanel>
{:else if error}
  <p role="alert">{error}</p>
{/if}

<style>
  label { display: flex; align-items: start; gap: 8px; font-size: 14px; }
  bdi { display: block; color: var(--fg2); font-size: 12px; }
  button { min-height: 42px; white-space: normal; }
  p { font-size: 13px; overflow-wrap: anywhere; }
  [role="alert"] { color: var(--danger); }
</style>
