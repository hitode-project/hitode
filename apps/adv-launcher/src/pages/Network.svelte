<script lang="ts">
  import { onMount } from "svelte";
  import Icon from "../components/Icon.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import {
    isCancelled,
    network,
    networkError,
    type FoundServer,
    type NetworkProgress,
    type Server,
    type ServerChild,
  } from "../lib/network.svelte";
  import { setPreparedFolder, storageSize } from "../lib/storage";

  type View = "servers" | "form" | "browse";
  let view = $state<View>("servers");
  let busy = $state(false);
  let problem = $state("");
  let found = $state<FoundServer[]>([]);
  let form = $state<Server>(blank());
  let password = $state("");
  let server = $state<Server | null>(null);
  let path = $state<string[]>([]);
  let children = $state<ServerChild[]>([]);
  let adding = $state<NetworkProgress | null>(null);
  /** Answers of folders the player already left are dropped. */
  let visit = 0;

  const nearby = $derived(found.filter((item) => !network.servers.some((known) => known.address === item.host)));
  const hasProgram = $derived(children.some((child) => !child.directory && child.name.toLowerCase().endsWith(".exe")));
  // The first level of an SMB server is its shares.
  const canAdd = $derived(!busy && !problem && path.length > (server?.kind === "smb" ? 1 : 0));
  const title = $derived(view === "servers" ? t("从网络添加")
    : view === "form" ? t(form.id ? "编辑服务器" : "添加服务器")
    : path.at(-1) ?? server?.name ?? "");
  const progress = $derived(!adding ? ""
    : adding.total ? t("正在下载程序文件 {0} / {1}", storageSize(adding.bytes), storageSize(adding.total))
    : t("正在读取文件列表（{0}）", adding.files));

  // Another address or account does not get the stored password.
  const keepsPassword = $derived(network.withPassword.includes(form.id) && network.servers.some((known) =>
    known.id === form.id && known.kind === form.kind && known.address === form.address.trim() && known.username === form.username));

  function blank(): Server {
    return { id: "", kind: "smb", name: "", address: "", username: "", allowHttp: false };
  }

  onMount(() => {
    void run(() => network.load());
    void network.find().then((servers) => (found = servers)).catch(() => {});
    return () => { if (adding) network.cancel(); };
  });

  $effect(() => {
    if (view === "servers" && !adding) return;
    return nav.onBack(() => { back(); return true; });
  });

  function back() {
    problem = "";
    if (adding) network.cancel();
    else if (view === "browse" && path.length) void open(path.slice(0, -1));
    else {
      visit++;
      busy = false;
      view = "servers";
    }
  }

  async function run(work: () => Promise<void>) {
    busy = true;
    problem = "";
    try {
      await work();
    } catch (error) {
      if (!isCancelled(error)) problem = networkError(error);
    } finally {
      busy = false;
    }
  }

  function edit(target: Server) {
    form = { ...target };
    password = "";
    problem = "";
    view = "form";
  }

  function connect() {
    const current = ++visit;
    void run(async () => {
      const saved = await network.save(form, password === "" && keepsPassword ? null : password);
      if (current === visit) enter(saved);
    });
  }

  function remove() {
    void run(async () => {
      await network.remove(form.id);
      view = "servers";
    });
  }

  function enter(target: Server) {
    server = target;
    view = "browse";
    void open([]);
  }

  async function open(next: string[]) {
    if (!server) return;
    const current = ++visit;
    path = next;
    children = [];
    busy = true;
    problem = "";
    try {
      const listed = await network.browse(server.id, next.join("/"));
      if (current === visit) children = listed;
    } catch (error) {
      if (current === visit) problem = networkError(error);
    } finally {
      if (current === visit) busy = false;
    }
  }

  function add() {
    const target = server;
    if (!target) return;
    adding = { files: 0, bytes: 0, total: 0 };
    void run(async () => {
      try {
        const folder = await network.add(target.id, path.join("/"), (step) => { if (adding) adding = step; });
        setPreparedFolder(folder);
        adding = null;
        nav.replace({ name: "import" });
      } finally {
        adding = null;
      }
    });
  }
</script>

<Subpage {title}>
  {#if problem}<p role="alert" class="destructive">{problem}</p>{/if}
  {#if view === "servers"}
    <p class="sub">{t("游戏留在服务器上，玩到哪里下到哪里，占用的本机空间有上限。存档只保存在本机。")}</p>
    {#each network.servers as item (item.id)}
      <div class="row">
        <button class="open" onclick={() => enter(item)}>
          <Icon name="disk" size={18} />
          <span class="names"><strong>{item.name}</strong><span class="sub">{item.address}</span></span>
        </button>
        <button class="quiet" aria-label={t("编辑服务器") + " " + item.name} onclick={() => edit(item)}>{t("编辑")}</button>
      </div>
    {/each}
    {#each nearby as item (item.host)}
      <div class="row">
        <button class="open" onclick={() => edit({ ...blank(), name: item.name, address: item.host })}>
          <Icon name="search" size={18} />
          <span class="names"><strong>{item.name}</strong><span class="sub">{t("在局域网中发现")}</span></span>
        </button>
      </div>
    {/each}
    <div class="acts"><button class="primary" onclick={() => edit(blank())}>{t("添加服务器")}</button></div>
  {:else if view === "form"}
    <div class="form">
      <SettingsSeg
        label={t("类型")}
        variant={device.phone ? "phone" : "page"}
        value={form.kind}
        onpick={(kind) => (form.kind = kind)}
        options={[{ value: "smb", label: "SMB" }, { value: "webdav", label: "WebDAV" }]}
      />
      <label>
        <span class="sub">{form.kind === "smb" ? t("服务器地址") : t("WebDAV 地址")}</span>
        <input type={form.kind === "smb" ? "text" : "url"} autocapitalize="off" autocorrect="off" spellcheck="false"
          placeholder={form.kind === "smb" ? "192.168.1.20" : "https://dav.example.com/games/"} bind:value={form.address} />
      </label>
      <label>
        <span class="sub">{t("名称（可选）")}</span>
        <input type="text" bind:value={form.name} />
      </label>
      <label>
        <span class="sub">{t("用户名")}</span>
        <input type="text" autocapitalize="off" autocorrect="off" spellcheck="false" autocomplete="username" bind:value={form.username} />
      </label>
      <label>
        <span class="sub">{t("密码或应用专用密码")}</span>
        <input type="password" autocomplete="current-password" bind:value={password}
          onkeydown={(event) => { if (event.key === "Enter" && form.address.trim() && !busy) connect(); }}
          placeholder={keepsPassword ? t("已保存（留空保持不变）") : ""} />
      </label>
      {#if form.kind === "webdav"}
        <div class="row">
          <span class="names">{t("允许非 HTTPS 连接")}<span class="sub">{t("账号和文件会不加密传输，只在自己的局域网中使用。")}</span></span>
          <SettingsSwitch touch={device.touch} label={t("允许非 HTTPS 连接")} checked={form.allowHttp} onchange={(on) => (form.allowHttp = on)} />
        </div>
      {/if}
      <div class="acts">
        <button class="primary" disabled={busy || !form.address.trim()} onclick={connect}>{busy ? t("正在连接…") : t("连接")}</button>
        {#if form.id}<button class="quiet destructive" disabled={busy} onclick={remove}>{t("移除服务器")}</button>{/if}
      </div>
    </div>
  {:else if adding}
    <p role="status">{progress}</p>
    <div class="acts"><button class="secondary" onclick={() => network.cancel()}>{t("取消")}</button></div>
  {:else}
    <p class="mono sub">{[server?.name, ...path].join(" / ")}</p>
    {#if busy}
      <p role="status" class="sub">{t("正在读取文件夹…")}</p>
    {:else if problem}
      <div class="acts"><button class="secondary" onclick={() => void open(path)}>{t("再试一次")}</button></div>
    {:else}
      {#each children as child (child.name)}
        <div class="row">
          {#if child.directory}
            <button class="open" onclick={() => void open([...path, child.name])}>
              <Icon name="folder" size={18} />
              <span class="names">{child.name}</span>
              <Icon name="chevron-right" size={15} />
            </button>
          {:else}
            <span class="open file"><Icon name="file" size={18} /><span class="names">{child.name}</span><span class="sub">{storageSize(child.size)}</span></span>
          {/if}
        </div>
      {:else}
        <p class="sub">{t("这个文件夹是空的")}</p>
      {/each}
    {/if}
    <div class="acts pinned">
      <button class="primary" disabled={!canAdd} onclick={add}>{t("添加这个文件夹")}</button>
      {#if canAdd && !hasProgram}<span class="sub">{t("这里没有看到游戏程序，请确认选的是游戏所在的文件夹。")}</span>{/if}
    </div>
  {/if}
</Subpage>

<style>
  .form { display: grid; gap: 14px; }
  label { display: grid; gap: 6px; }
  input {
    width: 100%;
    height: 40px;
    padding: 0 11px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg);
    color: var(--fg);
    /* Smaller text makes iOS zoom into a focused field. */
    font-size: 16px;
    box-sizing: border-box;
    outline: none;
  }
  input:focus { border-color: var(--accent); }
  .row { display: flex; align-items: center; gap: 10px; min-height: 52px; border-bottom: 1px solid var(--line); }
  .open {
    all: unset;
    flex: 1;
    min-width: 0;
    min-height: 52px;
    display: flex;
    align-items: center;
    gap: 12px;
    cursor: pointer;
  }
  .open:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .file { cursor: default; color: var(--fg3); }
  .names { flex: 1; min-width: 0; display: grid; gap: 2px; font-size: 14px; overflow-wrap: anywhere; }
  .sub { font-size: 12.5px; color: var(--fg3); overflow-wrap: anywhere; }
  .acts { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; margin-top: 18px; }
  .pinned { position: sticky; bottom: 0; padding: 12px 0; background: var(--bg); }
  :global([data-panels="cards"]) .pinned { background: var(--panel); }
</style>
