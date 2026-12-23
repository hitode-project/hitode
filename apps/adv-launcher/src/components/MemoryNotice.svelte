<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { t } from "../lib/i18n.svelte";
  import { inTauri } from "../lib/bridge";
  import { jit } from "../lib/jit.svelte";
  import { nav } from "../lib/nav.svelte";
  import Portal from "./Portal.svelte";
  import { prefs, savePrefs } from "../lib/prefs.svelte";

  /** The guide's answer, which tells both installations apart in full. */
  const GUIDE = "https://github.com/hitode-project/hitode/blob/master/docs/ios.zh-CN.md#未开启内存扩展";

  let dialog = $state<HTMLElement>();
  $effect(() => dialog?.focus({ preventScroll: true }));
  $effect(() => nav.onBack(() => { close(); return true; }));

  function close(): void {
    prefs.memoryNoticeSeen = true;
    savePrefs();
  }

  function guide(): void {
    if (!inTauri) window.open(GUIDE, "_blank", "noopener");
    else void invoke("plugin:opener|open_url", { url: GUIDE, with: "inAppBrowser" }).catch(() => {});
  }
</script>

<!-- iOS, once: installations from before IOS-MEM-4 lack the memory extension. -->
<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" aria-label={t("关闭")} onclick={close}></button>
  <div
    class="dialog"
    bind:this={dialog}
    role="alertdialog"
    aria-modal="true"
    aria-labelledby="memory-notice-title"
    tabindex="-1"
    onkeydown={(event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        close();
      }
    }}
  >
    <h2 id="memory-notice-title">{t("需要开启内存扩展")}</h2>
    <p>{t("当前安装没有开启 iOS 的内存扩展，游戏可能因为地址空间不足而无法启动。用旧版本的安装包或旧版 iloader 装的 Hitode 都需要重新安装一次。")}</p>
    {#if jit.status?.liveContainer}
      <p>{t("Hitode 装在 LiveContainer 里，用的是 LiveContainer 的签名：请在电脑上用 iloader 2.4.1 或更新版本覆盖安装 LiveContainer + SideStore，不要先删除 LiveContainer。Hitode 本身不用重装。")}</p>
    {:else}
      <p>{t("请在电脑上用 iloader 2.4.1 或更新版本的“导入 IPA”覆盖安装最新的 Hitode。不要先删除 Hitode，否则写在 C 盘的存档会一起删除。")}</p>
    {/if}
    <div class="actions">
      <button type="button" class="quiet" onclick={guide}>{t("查看说明")}</button>
      <button type="button" class="primary" onclick={close}>{t("知道了")}</button>
    </div>
  </div>
</div>
</Portal>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 100;
    display: grid;
    place-items: center;
    padding: 20px;
  }
  .scrim {
    all: unset;
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.42);
    animation: fade var(--motion-fast) ease;
  }
  .dialog {
    position: relative;
    background: var(--pop);
    color: var(--fg);
    padding: 22px 24px 20px;
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08);
    width: min(430px, calc(100vw - 32px));
    box-sizing: border-box;
    outline: none;
    animation: pop var(--motion-base) var(--ease-enter);
  }
  h2 {
    margin: 0 0 10px;
    font-size: 17px;
    line-height: 1.35;
    font-weight: 600;
  }
  p {
    margin: 0 0 8px;
    font-size: 13.5px;
    line-height: 1.6;
    color: var(--fg2);
  }
  p:last-of-type {
    margin-bottom: 0;
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    align-items: center;
    gap: 8px;
    margin-top: 20px;
  }
  .actions .quiet {
    height: 36px;
    padding: 0 14px;
    border-radius: 18px;
    display: inline-flex;
    align-items: center;
  }
  .actions .primary {
    height: 36px;
    padding: 0 18px;
    border-radius: 18px;
  }
  @keyframes fade {
    from { opacity: 0; }
    to { opacity: 1; }
  }
  @keyframes pop {
    from { opacity: 0; transform: translateY(6px) scale(0.98); }
    to { opacity: 1; transform: none; }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .dialog {
      animation: none;
    }
  }
</style>
