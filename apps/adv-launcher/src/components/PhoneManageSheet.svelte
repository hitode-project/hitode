<script lang="ts">
  import { popStar } from "../lib/star";
  import { MediaQuery } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import { dialogFocus } from "../lib/dialog-focus";
  import { t } from "../lib/i18n.svelte";
  import CoverEditor from "./CoverEditor.svelte";
  let cover = $state(false);
  import Vndb from "./Vndb.svelte";
  let metadata = $state(false);
  import EditTitle from "./EditTitle.svelte";
  let editing = $state(false);
  import Icon from "./Icon.svelte";
  import { lastGame } from "../lib/last-game.svelte";
  import { library } from "../lib/library.svelte";
  import { gameStorage, removeConfirmText, type RemovableCopy } from "../lib/game-storage.svelte";
  import { nav, type Route } from "../lib/nav.svelte";
  import type { Game } from "../lib/types";
  import { motionMs } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";

  // The phone "更多操作" sheet over the game detail page.
  interface Props {
    game: Game;
    returnTo: string | null;
    inDetail?: boolean;
    onclose: () => void;
    /** Called after the game was removed from the library; true if its internal copy was also deleted. */
    onremoved: (deletedFiles: boolean) => void;
  }

  let { game, returnTo, inDetail = false, onclose, onremoved }: Props = $props();

  let view = $state<"menu" | "confirm">("menu");
  let copyInfo = $state<RemovableCopy | null>(null);
  let deleteCopy = $state(false);
  let removing = $state(false);
  let removeError = $state("");
  const prompt = $derived(removeConfirmText(copyInfo, deleteCopy));

  $effect(() => {
    if (view !== "confirm") return;
    let active = true;
    deleteCopy = false;
    removeError = "";
    copyInfo = null;
    void gameStorage.removableCopy(game.id).then((info) => {
      if (active) copyInfo = info;
    });
    return () => { active = false; };
  });

  const centered = new MediaQuery("(max-height: 540px) and (min-width: 540px), (min-width: 700px)");
  const subdialog = $derived(cover || metadata || editing);

  function back() {
    if (removing) return true;
    if (cover) cover = false;
    else if (metadata) metadata = false;
    else if (editing) editing = false;
    else if (view === "confirm") {
      view = "menu";
      sheet?.focus({ preventScroll: true });
    }
    else onclose();
    return true;
  }

  $effect(() => nav.onBack(back, () => sheet));

  let drag: { id: number; x: number; y: number } | null = null;
  let dragging = $state(false);
  let offset = $state(0);

  function dragStart(event: PointerEvent & { currentTarget: HTMLElement }) {
    if (centered.current || !event.isPrimary || event.button !== 0) return;
    drag = { id: event.pointerId, x: event.clientX, y: event.clientY };
    dragging = true;
    try {
      event.currentTarget.setPointerCapture(event.pointerId);
    } catch {
      // Ignore synthetic events without an active pointer.
    }
  }

  function dragMove(event: PointerEvent) {
    if (drag?.id !== event.pointerId) return;
    const dy = event.clientY - drag.y;
    offset = dy > Math.abs(event.clientX - drag.x) ? dy : 0;
  }

  function dragEnd(event: PointerEvent) {
    if (event.type === "lostpointercapture" && event.target !== event.currentTarget) return;
    if (drag?.id !== event.pointerId) return;
    const dy = event.clientY - drag.y;
    const dismiss = event.type === "pointerup" && dy >= 64 && dy > Math.abs(event.clientX - drag.x);
    drag = null;
    dragging = false;
    offset = 0;
    if (dismiss) back();
  }

  let sheet = $state<HTMLElement>();
  $effect(() => {
    // Closing a nested editor removes the focused input. Put Escape and
    // keyboard navigation back on the underlying sheet.
    if (!subdialog) sheet?.focus({ preventScroll: true });
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape" && !sheet?.inert && !e.defaultPrevented && !e.isComposing && !subdialog) {
      e.preventDefault();
      back();
    }
  }

  function go(route: Route) {
    library.focus = returnTo;
    lastGame.id = game.id;
    nav.go(route);
    onclose();
  }

  async function remove() {
    if (removing) return;
    const target = prompt.targetCopy;
    removing = true;
    removeError = "";
    try {
      await gameStorage.removeGame(game.id, target);
      onremoved(!!target);
    } catch (error) {
      removeError = String(error);
    } finally {
      removing = false;
    }
  }

</script>

<svelte:window {onkeydown} />

{#if cover}<CoverEditor {game} onclose={() => (cover = false)} />{/if}
{#if metadata}<Vndb {game} onclose={() => (metadata = false)} />{/if}

{#if editing}<EditTitle {game} onclose={() => (editing = false)} />{/if}

{#if !subdialog}
<div class="pm">
  <button class="scrim" aria-label={t("关闭")} onclick={back} transition:fade|global={{ duration: motionMs("base") }}></button>
    <div
      class="sheet"
      class:dragging
      role="dialog"
      aria-modal="true"
      aria-label={t("更多操作")}
      tabindex="-1"
      {@attach dialogFocus}
      bind:this={sheet}
      style:translate={offset ? `0 ${offset}px` : undefined}
      transition:fly|global={{ y: centered.current ? 14 : 260, duration: motionMs(centered.current ? "base" : "medium") }}
    >
      <div class="grab-area" class:draggable={!centered.current} aria-hidden="true"
        onpointerdown={dragStart} onpointermove={dragMove} onpointerup={dragEnd} onpointercancel={dragEnd} onlostpointercapture={dragEnd}>
        <div class="grab"></div>
      </div>
      {#if view === "menu"}
        <div lang={textLang(game.title)} class="name">{game.title}</div>
        <div role="menu" aria-label={t("更多操作")} class="items">
          {#if !inDetail}
            <button class="si" role="menuitem" onclick={() => go({ name: "game-settings", gameId: game.id })}>
              <span class="ic"><Icon name="sliders" size={20} stroke={1.3} /></span>
              <span>{t("此游戏的设置…")}</span>
            </button>
            <button class="si" role="menuitemcheckbox" aria-checked={game.favorite}
              onclick={(event) => { popStar(event.currentTarget.querySelector("svg"), !game.favorite); void library.toggleFavorite(game.id); }}>
              <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill={game.favorite ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.2l1.7 3.6 3.9.5-2.9 2.7.7 3.9L8 11l-3.4 1.9.7-3.9L2.4 6.3l3.9-.5z"></path></svg>
              <span>{t("收藏")}</span>
              <span class="r ck" class:on={game.favorite}><Icon name="check" size={20} stroke={1.7} /></span>
            </button>
          {/if}
          <button class="si" role="menuitem" onclick={() => cover = true}>
            <span class="ic"><Icon name="image" size={20} stroke={1.3} /></span>
            <span>{t("更换封面")}</span>
          </button>
          <button class="si" role="menuitem" onclick={() => metadata = true}>
            <span class="ic vndb-tag" aria-hidden="true">VN</span>
            <span>{t("搜索／关联资料…")}</span>
          </button>
          <button class="si" role="menuitem" onclick={() => (editing = true)}>
            <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" aria-hidden="true"><path d="M10.6 2.6l2.8 2.8-7.7 7.7-3.4.6.6-3.4z"></path></svg>
            <span>{t("编辑标题…")}</span>
          </button>
          <button class="si" role="menuitemcheckbox" aria-checked={game.nsfw} onclick={() => void library.toggleNsfw(game.id)}>
            <span class="ic"><Icon name="eye-off" size={20} stroke={1.3} /></span>
            <span>{t("隐藏封面")}</span>
            <span class="r ck" class:on={game.nsfw}><Icon name="check" size={20} stroke={1.7} /></span>
          </button>
          <button class="si" role="menuitem" onclick={() => go({ name: "report", gameId: game.id })}>
            <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3.5 14V2.5M3.5 3h8.2l-1.7 3 1.7 3H3.5"></path></svg>
            <span>{t("报告问题…")}</span>
          </button>
          <div class="sep" role="separator"></div>
          <button class="si danger" role="menuitem" onclick={() => { view = "confirm"; sheet?.focus({ preventScroll: true }); }}>
            <svg class="ic" width="20" height="20" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M2.5 4.5h11M6.3 4.5V3h3.4v1.5M4 4.5l.6 8.6a1 1 0 0 0 1 .9h4.8a1 1 0 0 0 1-.9L12 4.5"></path></svg>
            <span>{t("从游戏库移除")}</span>
          </button>
        </div>
        <button class="cancel menu-cancel" onclick={onclose}>{t("取消")}</button>
      {:else}
        <div class="confirm">
          <div class="confirm-t">{t("从游戏库移除？")}</div>
          <div class="confirm-s">{prompt.subtitle}</div>
          {#if prompt.canDeleteCopy}
            <label class="copy-opt">
              <input type="checkbox" bind:checked={deleteCopy} disabled={removing} />
              <span>{t("同时删除内部副本（含存档，不可撤销）")}</span>
            </label>
          {/if}
          {#if removeError}<div class="confirm-err" role="alert">{removeError}</div>{/if}
        </div>
        <button class="cancel danger" disabled={removing} onclick={() => void remove()}>{prompt.action}</button>
        <button class="cancel" disabled={removing} onclick={back}>{t("取消")}</button>
      {/if}
    </div>
</div>
{/if}

<style>
  /* Tokens of the phone manage board that app.css does not define. */
  .pm {
    display: contents;
    --sheet: #ffffff;
    --press: rgba(24, 24, 22, 0.06);
    --seg-on: #ffffff;
    --knob: #ffffff;
    --off: rgba(24, 24, 22, 0.2);
    --scrim: rgba(0, 0, 0, 0.32);
  }
  :global(:root[data-theme="dark"]) .pm {
    --sheet: #1e1e20;
    --press: rgba(255, 255, 255, 0.06);
    --seg-on: #3a3a3e;
    --knob: #ececea;
    --off: rgba(255, 255, 255, 0.2);
    --scrim: rgba(0, 0, 0, 0.55);
  }

  .scrim {
    all: unset;
    position: fixed;
    inset: 0;
    z-index: 42;
    background: var(--scrim);
    cursor: pointer;
  }
  .sheet {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 43;
    box-sizing: border-box;
    max-width: 480px;
    margin: 0 auto;
    max-height: calc(100% - var(--safe-top) - 8px);
    overflow: auto;
    padding: 6px max(10px, var(--safe-right)) max(var(--safe-bottom), 16px) max(10px, var(--safe-left));
    border-radius: 22px 22px 0 0;
    background: var(--sheet);
    color: var(--fg);
    box-shadow: 0 -10px 40px rgba(0, 0, 0, 0.25);
    outline: none;
    scrollbar-width: none;
    transition: translate var(--motion-medium) var(--ease-enter);
  }
  .sheet::-webkit-scrollbar {
    display: none;
  }
  .sheet.dragging {
    transition: none;
  }
  @keyframes pop {
    from {
      opacity: 0;
      transform: translate(-50%, -48%) scale(0.96);
    }
    to {
      opacity: 1;
      transform: translate(-50%, -50%);
    }
  }
  @keyframes up {
    from {
      transform: translateY(100%);
    }
    to {
      transform: none;
    }
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  .grab-area {
    display: grid;
    place-items: center;
    min-height: 15px;
  }
  .grab-area.draggable {
    min-height: 28px;
    touch-action: none;
    cursor: grab;
  }
  .grab {
    width: 36px;
    height: 5px;
    border-radius: 3px;
    background: var(--line);
  }
  .name {
    flex: none;
    height: 36px;
    line-height: 36px;
    text-align: center;
    padding: 0 14px;
    font-size: 13px;
    color: var(--fg3);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .items {
    display: flex;
    flex-direction: column;
  }
  .si {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 14px;
    width: 100%;
    height: 52px;
    padding: 0 14px;
    border-radius: 12px;
    font-size: 16px;
    color: var(--fg);
    cursor: pointer;
    white-space: nowrap;
  }
  .si:active {
    background: var(--press);
  }
  .si .ic {
    flex: 0 0 auto;
    width: 20px;
    display: grid;
    place-items: center;
    color: var(--fg2);
  }
  .vndb-tag {
    font-size: 10px;
    font-weight: 700;
    letter-spacing: -0.02em;
    line-height: 1;
    padding: 3px 0;
    border-radius: 4px;
    border: 1.2px solid currentColor;
  }
  .si .r {
    margin-left: auto;
    display: flex;
    align-items: center;
  }
  .si.danger {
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
    margin: 4px 14px;
  }
  .cancel {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 52px;
    margin-top: 8px;
    border-radius: 26px;
    background: var(--field);
    font-size: 16px;
    font-weight: 500;
    color: var(--fg);
    cursor: pointer;
  }
  .cancel.danger {
    color: var(--danger);
  }
  .confirm {
    padding: 14px 14px 10px;
    text-align: center;
  }
  .confirm-t {
    font-size: 17px;
    font-weight: 600;
  }
  .confirm-s {
    margin-top: 6px;
    font-size: 14px;
    color: var(--fg3);
  }
  .copy-opt {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    margin-top: 12px;
    padding: 11px 14px;
    border-radius: 12px;
    background: var(--field);
    font-size: 14px;
    color: var(--fg2);
    text-align: left;
    cursor: pointer;
  }
  .copy-opt input {
    width: 18px;
    height: 18px;
    flex: 0 0 auto;
    accent-color: var(--danger);
  }
  .confirm-err {
    margin-top: 8px;
    font-size: 13px;
    color: var(--danger);
  }

  .si:focus-visible, .cancel:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }

  /* Landscape phones and tablets: show a compact centered dialog instead of a full-width bottom sheet. */
  @media (max-height: 540px) and (min-width: 540px), (min-width: 700px) {
    .sheet {
      left: 50%;
      right: auto;
      top: 50%;
      bottom: auto;
      transform: translate(-50%, -50%);
      margin: 0;
      width: min(360px, calc(100% - max(var(--safe-left), 16px) - max(var(--safe-right), 16px)));
      max-height: calc(100% - max(var(--safe-top), 12px) - max(var(--safe-bottom), 12px));
      padding: 8px 10px 10px;
      border-radius: 18px;
      border: 1px solid var(--line);
      box-shadow: 0 20px 54px rgba(0, 0, 0, 0.32);
    }
    .grab-area,
    .menu-cancel {
      display: none;
    }
    .name {
      height: 30px;
      line-height: 30px;
      font-size: 12.5px;
    }
    .si {
      height: 42px;
      gap: 12px;
      font-size: 14.5px;
      border-radius: 10px;
    }
    .cancel {
      height: 42px;
      border-radius: 21px;
      font-size: 14.5px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .sheet {
      animation: none;
    }
  }
</style>
