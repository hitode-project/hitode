<script lang="ts">
  import { androidStorage } from "../lib/android-access.svelte";
  import { device } from "../lib/device.svelte";
  import { folderChoice, type FolderChoicePrompt } from "../lib/folder-choice.svelte";
  import { nav } from "../lib/nav.svelte";
  import { t } from "../lib/i18n.svelte";
  import { storageSize } from "../lib/storage";

  let dialog = $state<HTMLDialogElement>();
  let busy = $state(false);
  let denied = $state(false);
  let error = $state("");
  const prompt = $derived(folderChoice.prompt);
  /** The last prompt, still readable while its dialog leaves. */
  let held = $state.raw<FolderChoicePrompt | null>(null);
  $effect.pre(() => { if (prompt) held = prompt; });

  $effect(() => {
    void prompt?.mode;
    busy = false;
    denied = false;
    error = "";
  });

  $effect(() => {
    const active = prompt;
    if (active) return nav.onBack(() => { active.resolve(null); return true; });
  });

  $effect(() => {
    if (!dialog) return;
    if (prompt && !dialog.open) dialog.showModal();
    if (!prompt && dialog.open) dialog.close();
  });

  async function grant(active: FolderChoicePrompt) {
    if (busy) return;
    busy = true;
    error = "";
    try {
      const granted = await androidStorage.request();
      if (folderChoice.prompt !== active) return;
      if (granted) active.resolve("granted");
      else denied = true;
    } catch (cause) {
      if (folderChoice.prompt === active) error = String(cause);
    } finally {
      busy = false;
    }
  }
</script>

<dialog
  bind:this={dialog}
  class="soft"
  class:phone={device.phone}
  aria-labelledby="folder-choice-title"
  oncancel={(e) => { e.preventDefault(); if (!busy) prompt?.resolve(null); }}
  onclick={(e) => { if (e.target === dialog && !busy) prompt?.resolve(null); }}
>
  {#if held}
    {@const prompt = held}
    <div class="sheet">
      {#if device.phone}<span class="grab" aria-hidden="true"></span>{/if}
      {#if prompt.mode === "permission"}
        <div class="badge" aria-hidden="true">
          <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round"><path d="M11.5 19H4.5A1.5 1.5 0 0 1 3 17.5v-11A1.5 1.5 0 0 1 4.5 5h4.2l2 2h8.8A1.5 1.5 0 0 1 21 8.5V11"></path><path d="M18 13.2l3.5 1.3v2.7c0 2.2-1.5 3.8-3.5 4.6-2-.8-3.5-2.4-3.5-4.6v-2.7z"></path></svg>
        </div>
        <h2 id="folder-choice-title" class="ttl">{t("允许访问游戏文件夹")}</h2>
        {#if error || denied}
          <p class="line">{error || t(androidStorage.legacy ? "尚未开启。若系统不再弹窗，请再次点击“去授权”前往应用信息开启存储权限。" : "尚未开启。若开关置灰，请在系统“应用信息”右上角允许“受限设置”。")}</p>
        {/if}
        <div class="acts">
          <button class="primary" disabled={busy} onclick={() => void grant(prompt)}>
            <span>{t("去授权")}</span>
            <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 4h6v6M12 4l-7.5 7.5"></path></svg>
          </button>
          <button class="secondary" disabled={busy} onclick={() => prompt.resolve("copy")}>
            {prompt.bytes !== null && prompt.bytes >= 0
              ? t("复制到 Hitode · {0}", storageSize(prompt.bytes))
              : t("复制到 Hitode")}
          </button>
          <button class="quiet" disabled={busy} onclick={() => prompt.resolve(null)}>{t("取消")}</button>
        </div>
      {:else if prompt.mode !== "copy"}
        <div class="badge" aria-hidden="true">
          <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round"><path d="M3 6.5A1.5 1.5 0 0 1 4.5 5h4.2l2 2h8.8A1.5 1.5 0 0 1 21 8.5v9a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 17.5z"></path></svg>
        </div>
        <h2 id="folder-choice-title" class="ttl">
          {t(prompt.mode === "mismatch" ? "可能无法直接读取游戏文件夹" : prompt.mode === "empty" ? "点“打开”没有反应？" : "无法访问游戏文件夹")}
        </h2>
        <p class="line">
          {t(prompt.mode === "mismatch"
            ? "当前安装的包名与签名不一致，在“文件”里点“打开”可能没有反应。可以改为复制到 Hitode 后导入，副本会额外占用空间。"
            : "当前签名可能不允许直接读取外部文件夹。可以改为复制到 Hitode 后导入，副本会额外占用空间。")}
        </p>
        <div class="acts">
          <button class="primary" onclick={() => prompt.resolve("copy")}>{t("复制后导入")}</button>
          {#if prompt.mode === "mismatch"}
            <button class="quiet" onclick={() => prompt.resolve("direct")}>{t("直接选择")}</button>
          {:else}
            <button class="quiet" onclick={() => prompt.resolve(null)}>{t("取消")}</button>
          {/if}
        </div>
      {:else}
        <div class="badge" aria-hidden="true">
          <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round"><rect x="6" y="2.5" width="12" height="19" rx="2.5"></rect><path d="M12 7.5v7M9 11.5l3 3 3-3"></path></svg>
        </div>
        <h2 id="folder-choice-title" class="ttl">{t("复制到 Hitode")}</h2>
        <p class="line">
          {#if error}
            {error}
          {:else if prompt.bytes === null}
            {t("正在计算大小…")}
          {:else if prompt.bytes >= 0}
            {t("原文件会保留。副本预计额外占用 {0}。", storageSize(prompt.bytes))}
          {/if}
        </p>
        <div class="acts">
          <button class="primary" onclick={() => prompt.resolve("copy")}>{t("复制到 Hitode")}</button>
          <button class="quiet" onclick={() => prompt.resolve(null)}>{t("取消")}</button>
        </div>
      {/if}
    </div>
  {/if}
</dialog>

<style>
  dialog {
    --tint: color-mix(in srgb, var(--accent) 13%, transparent);
    --badge: var(--accent);
    --grab: var(--grab-fill);
    box-sizing: border-box;
    margin: auto;
    padding: 0;
    border: 0;
    background: transparent;
    color: var(--fg);
    max-width: none;
    max-height: none;
    width: min(440px, calc(100% - 48px));
    overflow: visible;
  }
  dialog::backdrop {
    background: var(--scrim);
  }
  dialog.phone {
    position: fixed;
    inset: auto 0 0 0;
    margin: 0;
    width: 100%;
    opacity: 1;
  }
  dialog.phone:not([open]) { transform: translateY(100%); }
  dialog.phone[open] { transition-duration: var(--motion-slow); }
  @starting-style {
    dialog.phone[open] { opacity: 1; transform: translateY(100%); }
  }
  .sheet {
    box-sizing: border-box;
    padding: 32px 28px 20px;
    border-radius: 24px;
    background: var(--sheet);
    box-shadow: 0 20px 60px rgba(0, 0, 0, 0.22);
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
  }
  dialog.phone .sheet {
    padding: 10px calc(var(--safe-right) + 24px) max(20px, var(--safe-bottom)) calc(var(--safe-left) + 24px);
    border-radius: 24px 24px 0 0;
    box-shadow: 0 -10px 40px rgba(0, 0, 0, 0.25);
  }
  .grab {
    width: 36px;
    height: 5px;
    border-radius: 3px;
    background: var(--grab);
    margin-bottom: 22px;
  }
  .badge {
    width: 56px;
    height: 56px;
    border-radius: 28px;
    display: grid;
    place-items: center;
    background: var(--tint);
    color: var(--badge);
  }
  .ttl {
    margin: 16px 0 0;
    font-size: 20px;
    line-height: 1.35;
    font-weight: 600;
  }
  .line {
    margin: 8px 0 0;
    font-size: 14px;
    line-height: 1.55;
    color: var(--fg2);
    text-wrap: pretty;
  }
  .acts {
    align-self: stretch;
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 28px;
  }
  .acts .primary,
  .acts .secondary {
    height: 48px;
    padding: 0 28px;
    border-radius: 24px;
    font-size: 15px;
    font-weight: 500;
  }
  .acts .quiet {
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
    height: 44px;
    padding: 0 16px;
    border-radius: 22px;
    font-size: 14px;
  }
</style>
