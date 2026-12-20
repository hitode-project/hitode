<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { sourceInfo, type MetadataSource } from "../lib/metadata.svelte";
  import { nav } from "../lib/nav.svelte";
  import Portal from "./Portal.svelte";

  /** Called once with the user's choice; dismissing chooses manual search. */
  let { source, onchoose }: { source: MetadataSource; onchoose: (automatic: boolean) => void } = $props();
  const provider = $derived(sourceInfo(source));
  let dialog = $state<HTMLElement>();
  $effect(() => dialog?.focus({ preventScroll: true }));
  $effect(() => nav.onBack(() => { onchoose(false); return true; }));
</script>

<Portal>
  <div class="backdrop">
  <button type="button" class="scrim" aria-label={t("关闭")} onclick={() => onchoose(false)}></button>
  <div
    class="dialog"
    bind:this={dialog}
    role="dialog"
    aria-modal="true"
    aria-labelledby="vndb-consent-title"
    tabindex="-1"
    onkeydown={(event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onchoose(false);
      }
    }}
  >
    <h2 id="vndb-consent-title">{t("导入时自动搜索 {0}？", provider.label)}</h2>
    <p>{t("导入游戏时，Hitode 可以把游戏名发送到 {0}（{1}），搜索候选作品供你选择。只发送游戏名，不发送文件、路径或游玩记录。", provider.label, provider.host)}</p>
    <p class="hint">{t("你可以随时在设置中更改。")}</p>
    <div class="actions">
      <button type="button" class="quiet" onclick={() => onchoose(false)}>{t("仅手动搜索")}</button>
      <button type="button" class="primary" onclick={() => onchoose(true)}>{t("自动搜索")}</button>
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
    animation: fade 0.16s ease;
  }
  .dialog {
    position: relative;
    background: var(--pop);
    color: var(--fg);
    padding: 22px 24px 20px;
    border-radius: 16px;
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.24), 0 2px 8px rgba(0, 0, 0, 0.08);
    width: min(420px, calc(100vw - 32px));
    box-sizing: border-box;
    outline: none;
    animation: pop 0.18s cubic-bezier(0.2, 0.8, 0.2, 1);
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
  .hint {
    margin-bottom: 0;
    font-size: 12.5px;
    color: var(--fg3);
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
