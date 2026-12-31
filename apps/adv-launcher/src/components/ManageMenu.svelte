<script lang="ts">
  import { GameLocale } from "../lib/windows-tools.svelte";
  import LocalePicker from "./LocalePicker.svelte";
  import { call } from "../lib/bridge";
  import { notice } from "../lib/notice.svelte";
  import { device } from "../lib/device.svelte";
  import { popStar } from "../lib/star";
  import { fly } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import { library } from "../lib/library.svelte";
  import { gameStorage, removeConfirmText, type GameCopy, type RemovableCopy } from "../lib/game-storage.svelte";
  import { returnFocus } from "../lib/dialog-focus";
  import { lanSync } from "../lib/save-sync.svelte";
  import { nav } from "../lib/nav.svelte";
  import { canRevealGame, revealGame, revealLabel } from "../lib/reveal";
  import type { Game } from "../lib/types";
  import { motionMs } from "../lib/reduced-motion";

  // The "更多操作" menu of the manage screen's detail panel, also used as the
  // desktop card context menu when `position` is given.
  interface Props {
    game: Game;
    onclose: () => void;
    /** The dialogs open from the page, so the menu can close under them. */
    onvndb: () => void;
    oncover: () => void;
    onrename: () => void;
    onremove: (copy: GameCopy | null) => Promise<void> | void;
    /** Fixed viewport anchor for a card right-click menu. */
    position?: { x: number; y: number } | null;
    /** When provided, prepends launch / favorite / settings / reveal actions. */
    canLaunch?: boolean;
    onlaunch?: (game: Game) => void;
    onsettings?: (game: Game) => void;
  }

  let {
    game,
    onclose,
    onvndb,
    oncover,
    onrename,
    onremove,
    position = null,
    canLaunch = false,
    onlaunch,
    onsettings,
  }: Props = $props();

  const locale = new GameLocale(() => game);
  const showLocale = $derived(locale.supported && !!locale.tools.path && !!locale.tools.settings);
  let confirming = $state(false);
  let copyInfo = $state<RemovableCopy | null>(null);
  let deleteCopy = $state(false);
  let removing = $state(false);
  let removeError = $state("");
  const prompt = $derived(removeConfirmText(copyInfo, deleteCopy));
  let menu = $state<HTMLElement>();

  $effect(() => {
    if (!confirming) return;
    let active = true;
    deleteCopy = false;
    removeError = "";
    copyInfo = null;
    void gameStorage.removableCopy(game.id).then((info) => {
      if (active) copyInfo = info;
    });
    return () => { active = false; };
  });

  async function removeConfirmed() {
    if (removing) return;
    removing = true;
    removeError = "";
    try {
      await onremove(prompt.targetCopy);
    } catch (error) {
      removeError = String(error);
    } finally {
      removing = false;
    }
  }

  function items(): HTMLElement[] {
    return menu ? Array.from(menu.querySelectorAll<HTMLElement>('[role^="menuitem"]:not(:disabled), select:not(:disabled)')) : [];
  }

  // Focus moves into the menu (or its confirm step) as it opens; arrow keys reach the items.
  let placed = $state<{ left: number; top: number } | null>(null);
  $effect(() => {
    void confirming;
    menu?.focus();
    void showLocale;
    if (!position || !menu) {
      placed = null;
      return;
    }
    const pad = 10;
    const w = menu.offsetWidth || 256;
    const h = menu.offsetHeight || 300;
    const left = Math.max(pad, Math.min(position.x, window.innerWidth - w - pad));
    const top = Math.max(pad, Math.min(position.y, window.innerHeight - h - pad));
    placed = { left, top };
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      if (removing) return;
      if (confirming) confirming = false;
      else onclose();
      return;
    }
    if (e.target instanceof HTMLSelectElement) return;
    const list = items();
    if (!list.length) return;
    const i = list.indexOf(e.target as HTMLElement);
    let n = -1;
    if (e.key === "ArrowDown") n = (i + 1) % list.length;
    else if (e.key === "ArrowUp") n = i < 0 ? list.length - 1 : (i - 1 + list.length) % list.length;
    else if (e.key === "Home") n = 0;
    else if (e.key === "End") n = list.length - 1;
    if (n >= 0) {
      e.preventDefault();
      list[n]?.focus();
    }
  }

  async function createShortcut(target: Game) {
    try {
      const name = await call<string>("windows_create_shortcut", { id: target.id }, "");
      notice.status = t("已在桌面创建 {0}", name || target.title);
    } catch {
      notice.error = t("无法创建快捷方式，请检查主程序和桌面写入权限。");
    }
  }

  function go(run: (game: Game) => void) {
    // The game goes with the menu.
    const target = game;
    onclose();
    run(target);
  }

  $effect(() =>
    nav.onBack(() => {
      if (removing) return true;
      if (confirming) confirming = false;
      else onclose();
      return true;
    }),
  );
</script>



<div
  class="menu"
  class:fixed={position !== null}
  style={position ? `left: ${placed?.left ?? position.x}px; top: ${placed?.top ?? position.y}px` : undefined}
  role="menu"
  aria-label={t("更多操作")}
  tabindex="-1"
  bind:this={menu}
  {@attach returnFocus}
  {onkeydown}
  transition:fly={{ y: -4, duration: motionMs("fast") }}
>
  {#if !confirming}
    {#if onlaunch}
      {#if device.canLaunch}
        <button class="mi" role="menuitem" disabled={!canLaunch} onclick={() => go(onlaunch)}>
          <span class="ic"><Icon name="play" size={14} /></span>
          <span>{game.lastPlayed === null ? t("开始游戏") : t("继续游戏")}</span>
        </button>
      {/if}
      <button class="mi" role="menuitemcheckbox" aria-checked={game.favorite}
              onclick={(event) => { popStar(event.currentTarget.querySelector("svg"), !game.favorite); void library.toggleFavorite(game.id); }}>
        <span class="ic">
          <svg width="15" height="15" viewBox="0 0 16 16" fill={game.favorite ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.7 3.9L8 11l-3.4 1.9.7-3.9L2.4 6.3l3.9-.5z"></path></svg>
        </span>
        <span>{t("收藏")}</span>
        <span class="r ck" class:on={game.favorite}><Icon name="check" stroke={1.8} /></span>
      </button>
      {#if onsettings}
        <button class="mi" role="menuitem" onclick={() => go(onsettings)}>
          <span class="ic"><Icon name="sliders" size={15} /></span>
          <span>{t("此游戏的设置")}</span>
        </button>
      {/if}
      {#if canRevealGame()}
        <button class="mi" role="menuitem" disabled={!canLaunch} onclick={() => go(revealGame)}>
          <span class="ic"><Icon name="folder" size={15} /></span>
          <span>{t(revealLabel())}</span>
        </button>
      {/if}
      <div class="sep" role="separator"></div>
    {/if}
    {#if showLocale}
      <div class="locale">
        <span>Locale Emulator</span>
        <LocalePicker {locale} />
      </div>
    {/if}
    {#if game.offline === "unlinked"}
      <button class="mi send" role="menuitem" disabled={!!library.relocating} onclick={() => go(g => void library.relocate(g.id))}>
        <span class="ic"><Icon name="folder" /></span>
        <span>{t("关联本机文件夹…")}</span>
      </button>
    {/if}
    {#if device.windowsNative && !game.setup && !game.offline}
      <button class="mi send" role="menuitem" onclick={() => go(createShortcut)}>
        <span class="ic"><Icon name="play" size={14} /></span>
        <span>{t("创建桌面快捷方式")}</span>
      </button>
    {/if}
    {#if device.windowsNative && !game.setup && !game.offline && lanSync.status?.peers.some(peer => peer.platform !== "windows")}
      <button class="mi send" role="menuitem" onclick={() => go(target => nav.go({ name: "save-sync" }, { shareGame: target.id }))}>
        <svg class="ic" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-linejoin="round" aria-hidden="true">
          <path d="M2 2l12 6-12 6 2-6zM4 8h10" />
        </svg>
        <span>{t("发送到已配对设备…")}</span>
      </button>
    {/if}
    <button class="mi" role="menuitem" aria-haspopup="dialog" onclick={oncover}>
      <span class="ic"><Icon name="image" size={15} /></span>
      <span>{t("更换封面")}</span>
    </button>
    <button class="mi" role="menuitem" onclick={() => go((game) => nav.go({ name: "game-review", gameId: game.id }))}>
      <span class="ic"><Icon name="review" size={15} /></span>
      <span>{t("游玩记录与评价")}</span>
    </button>
    <button class="mi" role="menuitem" aria-haspopup="dialog" onclick={onvndb}>
      <span class="ic"><Icon name="search" size={15} /></span>
      <span>{t("搜索／关联资料…")}</span>
    </button>
    <button class="mi" role="menuitem" aria-haspopup="dialog" onclick={onrename}>
      <svg class="ic" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M10.6 2.6l2.8 2.8-7.7 7.7-3.4.6.6-3.4z"></path></svg>
      <span>{t("编辑标题…")}</span>
    </button>
    <button class="mi" role="menuitemcheckbox" aria-checked={game.nsfw} onclick={() => void library.toggleNsfw(game.id)}>
      <span class="ic"><Icon name="eye-off" /></span>
      <span>{t("隐藏封面")}</span>
      <span class="r ck" class:on={game.nsfw}><Icon name="check" stroke={1.8} /></span>
    </button>
    <button class="mi" role="menuitem" onclick={() => go((game) => nav.go({ name: "report", gameId: game.id }))}>
      <svg class="ic" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 14V2.5M3.5 3h8.2l-1.7 3 1.7 3H3.5"></path></svg>
      <span>{t("报告问题…")}</span>
    </button>
    <div class="sep" role="separator"></div>
    <button class="mi danger" role="menuitem" onclick={() => (confirming = true)}>
      <svg class="ic" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M2.5 4.5h11M6.3 4.5V3h3.4v1.5M4 4.5l.6 8.6a1 1 0 0 0 1 .9h4.8a1 1 0 0 0 1-.9L12 4.5"></path></svg>
      <span>{t("从游戏库移除")}</span>
    </button>
  {:else}
    <div class="confirm">
      <div class="confirm-title">{t("从游戏库移除？")}</div>
      <div class="confirm-hint">{prompt.subtitle}</div>
    </div>
    {#if prompt.canDeleteCopy}
      <label class="mcopy">
        <input type="checkbox" bind:checked={deleteCopy} disabled={removing} />
        <span>{t("同时删除内部副本（含存档，不可撤销）")}</span>
      </label>
    {/if}
    {#if removeError}<div class="merr" role="alert">{removeError}</div>{/if}
    <div class="confirm-actions">
      <button class="mbtn" role="menuitem" disabled={removing} onclick={() => (confirming = false)}>{t("取消")}</button>
      <button class="mbtn danger" role="menuitem" disabled={removing} onclick={() => void removeConfirmed()}>{prompt.action}</button>
    </div>
  {/if}
</div>

<style>
  .locale {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: var(--label-gap);
    padding: var(--label-gap) var(--control-padding);
    font-size: var(--text-caption);
    color: var(--fg2);
  }
  .menu {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    z-index: 6;
    width: 256px;
    box-sizing: border-box;
    padding: var(--menu-padding);
    border-radius: var(--menu-radius);
    background: var(--menu-bg);
    box-shadow: var(--menu-shadow);
    max-height: calc(100vh - 28px);
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    outline: none;
  }
  :global([data-layout="floating"]) .menu {
    border-radius: var(--dialog-radius);
    padding: 10px;
  }
  :global([data-layout="floating"]) .menu:not(.fixed) {
    top: auto;
    bottom: calc(100% + 10px);
    right: 0;
  }
  .menu.fixed {
    position: fixed;
    right: auto;
    z-index: var(--z-popover);
  }
  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(-4px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  .mi {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    min-height: var(--action-height);
    padding: 0 10px;
    border-radius: var(--nav-radius);
    font-size: var(--text-body);
    color: var(--fg);
    cursor: pointer;
    white-space: nowrap;
  }
  .mi.send { white-space: normal; padding-block: var(--label-gap); }
  .mi .ic {
    flex: 0 0 auto;
    width: 16px;
    display: grid;
    place-items: center;
    color: var(--fg2);
  }
  .mi:hover:not(:disabled) {
    background: var(--hover);
  }
  .mi:disabled {
    opacity: 0.42;
    cursor: default;
  }
  .mi:focus-visible {
    background: var(--hover);
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .mi .r {
    margin-left: auto;
    display: flex;
    align-items: center;
  }
  .mi.danger {
    color: var(--danger);
  }
  .ck {
    color: var(--accent);
    opacity: 0;
    transition: opacity var(--motion-fast) ease;
  }
  .ck.on {
    opacity: 1;
  }
  .sep {
    height: 1px;
    background: var(--line);
    margin: 5px 4px;
  }
  .mbtn {
    all: unset;
    box-sizing: border-box;
    min-height: var(--action-height-sm);
    padding: 0 12px;
    display: flex;
    align-items: center;
    border-radius: var(--radius-pill);
    font-size: var(--text-body);
    cursor: pointer;
    color: var(--fg2);
  }
  .mbtn:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .mbtn.danger {
    background: var(--field);
    color: var(--danger);
    font-weight: 500;
  }
  .mbtn.danger:hover {
    background: var(--sel);
  }
  .mbtn:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .confirm { padding: var(--inline-gap) var(--control-padding) var(--nav-inset); }
  .confirm-title { font-size: var(--text-body); font-weight: 500; }
  .confirm-hint { margin-top: var(--nav-inset); font-size: var(--text-caption); color: var(--fg3); }
  .confirm-actions { display: flex; justify-content: flex-end; gap: var(--label-gap); padding: var(--inline-gap) var(--nav-inset) var(--nav-inset); }
  .mcopy {
    display: flex;
    align-items: flex-start;
    gap: 7px;
    margin: 6px 10px 2px;
    font-size: var(--text-caption);
    line-height: 1.35;
    color: var(--fg2);
    cursor: pointer;
  }
  .mcopy input {
    margin-top: 2px;
    accent-color: var(--danger);
  }
  .merr {
    margin: 4px 10px 0;
    font-size: var(--text-caption);
    color: var(--danger);
  }
  @media (prefers-reduced-motion: reduce) {
    .menu {
      animation: none;
    }
  }
</style>
