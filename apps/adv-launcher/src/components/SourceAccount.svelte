<script lang="ts">
  import { onMount, tick } from "svelte";
  import { invokeHost, preview } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { SOURCES, type Source } from "../lib/metadata";
  import { binding, bindings } from "../lib/play-sync.svelte";
  import Icon from "./Icon.svelte";

  let { source }: { source: Source } = $props();
  const config = $derived(SOURCES[source].account);
  const slot = $derived(bindings[source]);
  let panel = $state<"connect" | "disconnect" | null>(null);
  let token = $state("");
  let field = $state<HTMLInputElement>();
  let waitingForBrowser = $state(false);

  onMount(() => { void binding(source, "account"); });

  async function begin() {
    if (preview) {
      await binding(source, "connect");
      return;
    }
    panel = "connect";
    await tick();
    field?.focus();
  }

  function close() {
    token = "";
    panel = null;
  }

  async function connect() {
    waitingForBrowser = !config.tokenUrl;
    const pending = binding(source, "connect", config.tokenUrl ? token : undefined);
    token = "";
    await pending;
    waitingForBrowser = false;
    if (slot.account || slot.locked) close();
  }

  async function openToken() {
    if (!config.tokenUrl) return;
    try { await invokeHost("plugin:opener|open_url", { url: config.tokenUrl }); }
    catch { slot.error = "无法打开浏览器或接收授权回调。"; }
  }

  async function cancelLogin() {
    try { await invokeHost("play_cancel_login"); }
    catch { slot.error = "无法打开浏览器或接收授权回调。"; }
  }
</script>

<div class="account" role="group" aria-labelledby={"source-" + source}>
  {#if slot.account}
    <span class="user"><Icon name="check" size={14} />{slot.account.name}</span>
    {#if !slot.account.persistent}<small>{t("仅本次会话")}</small>{/if}
  {/if}
  {#if slot.busy}
    <span role="status">{t("处理中…")}</span>
    {#if waitingForBrowser}
      <button class="action" onclick={cancelLogin}>{t("取消")}</button>
    {/if}
  {:else if panel === "disconnect"}
    <p>{t("只删除此设备的凭据。要撤销授权，请到平台账号设置操作。")}</p>
    <button class="action" onclick={close}>{t("取消")}</button>
    <button class="action danger" onclick={() => { close(); void binding(source, "disconnect"); }}>{t("确认解绑")}</button>
  {:else if slot.account || slot.locked}
    <button class="action muted" onclick={() => panel = "disconnect"}>{t("解除绑定")}</button>
    {#if slot.locked}<button class="action" onclick={() => void binding(source, "account")}>{t("刷新")}</button>{/if}
  {:else if panel === "connect"}
    <form onsubmit={(event) => { event.preventDefault(); void connect(); }}>
      {#if config.lookupNotice}<p>{t(config.lookupNotice)}</p>{/if}
      <p>{t(config.description)}</p>
      {#if config.tokenUrl}
        <label>{t("个人访问令牌")}
          <input bind:this={field} type="password" autocomplete="off" autocapitalize="none" spellcheck="false" maxlength="8192" required bind:value={token} />
        </label>
        <button type="button" class="link" onclick={openToken}>{t("获取令牌")}</button>
      {/if}
      <p>{t("令牌由设备加密保存。无法使用设备保护时，重启后需重新绑定。")}</p>
      <div class="actions">
        <button type="button" class="quiet" onclick={close}>{t("取消")}</button>
        <button class="primary" disabled={!!config.tokenUrl && !token.trim()}>{t(config.tokenUrl ? "验证并绑定" : "浏览器登录")}</button>
      </div>
    </form>
  {:else}
    <button class="action" onclick={begin}>
      {t(preview ? "模拟绑定" : "绑定账号")}
      {#if !preview}<Icon name="chevron-down" size={12} />{/if}
    </button>
  {/if}
  {#if slot.error}<p class="danger" role="alert">{t(slot.error)}</p>{/if}
</div>

<style>
  .account, .actions { display: flex; align-items: center; flex-wrap: wrap; gap: var(--nav-inset) var(--inline-gap); font-size: var(--text-body); }
  .account { min-height: var(--control-height); }
  .user, .action { display: inline-flex; align-items: center; gap: var(--nav-inset); }
  .user { color: var(--ok); overflow-wrap: anywhere; }
  .user :global(svg) { flex: none; }
  .action { border: none; padding: var(--nav-inset) var(--control-padding); min-height: var(--control-height); border-radius: var(--radius-pill); color: var(--accent); background: var(--field); cursor: pointer; }
  .action:hover { background: var(--sel); }
  .action:focus-visible, input:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .muted { color: var(--fg2); margin-left: auto; }
  small { font-size: var(--text-caption); color: var(--fg3); }
  p { margin: 0; flex-basis: 100%; font-size: var(--text-body); line-height: 1.5; color: var(--fg2); }
  form, label { display: grid; grid-template-columns: minmax(0, 1fr); gap: var(--inline-gap); width: 100%; }
  form { padding: 5px 0; }
  input { box-sizing: border-box; width: 100%; font-size: var(--input-size); padding: var(--control-padding); background: var(--control-fill); border-radius: var(--radius-control); border: 1px solid var(--line); }
  .actions { justify-content: flex-end; }
  .link { justify-self: start; color: var(--accent); }
  .danger { color: var(--danger); }
</style>
