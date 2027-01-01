<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { unfold } from "../lib/transitions";
  import { t } from "../lib/i18n.svelte";
  import ArchTag from "../components/ArchTag.svelte";
  import ExeSelect from "../components/ExeSelect.svelte";
  import Icon from "../components/Icon.svelte";
  import PhoneImportFooter from "../components/PhoneImportFooter.svelte";
  import PhoneImportHeader from "../components/PhoneImportHeader.svelte";
  import PhoneImportMini from "../components/PhoneImportMini.svelte";
  import PhoneImportPage from "../components/PhoneImportPage.svelte";
  import PhoneImportPermission from "../components/PhoneImportPermission.svelte";
  import { inTauri } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { depthLabel, SCAN_DEPTHS, SCAN_ENC_OPTIONS, scanLocked, scanNote, ScanPick } from "../lib/import-flow.svelte";
  import { nav } from "../lib/nav.svelte";
  import { segGlide } from "../lib/seg-glide";
  import { textLang } from "../lib/text-lang";

  const ios = $derived(device.platform === "ios");
  const platformReady = $derived(!inTauri || device.version !== "browser preview");
  // On iOS every folder is picked through Files via the upfront sheet; on Android the
  // system folder picker opens directly and prompts only if all-files access or copy is needed.
  let sheetDone = $state(false);
  const sheetOpen = $derived(platformReady && ios && !sheetDone);

  const scan = new ScanPick();
  // The folder picker opens once iOS Files guidance (if applicable) is settled.
  $effect(() => {
    if (platformReady && (!ios || sheetDone)) void scan.begin();
  });
</script>

<PhoneImportPage>
  <div class="base" inert={sheetOpen}>
    <PhoneImportHeader label={t("取消")} title={t("添加文件夹")} onclose={() => nav.back()} />

    <main class="scroll body">
      <div>
        <h1 class="phone-h1">{t("添加文件夹")}</h1>
        {#if !sheetOpen}<div class="mono" style="margin-top: 6px">{displayWinPath(scan.root)}</div>{/if}
      </div>

      {#if !sheetOpen}
        <div style="display: flex; flex-direction: column; gap: 10px">
          <div class="lbl" id="p-lbl-depth">{t("子文件夹层数")}</div>
          <div class="seg" {@attach segGlide} role="group" aria-labelledby="p-lbl-depth">
            {#each SCAN_DEPTHS as n (n)}
              <button disabled={scan.adding || scan.done} class:on={scan.depth === n} aria-pressed={scan.depth === n} aria-label={depthLabel(n)} onclick={() => scan.setDepth(n)}
                >{n}</button
              >
            {/each}
          </div>
        </div>

        {#if scan.phase === "ready" && scan.error}<div class="status err" role="alert">{scan.error}</div>{/if}
        {#if scan.phase !== "ready"}
          <div class="status" class:err={scan.phase === "error"} role="status">{scan.phase === "error" ? scan.error : scan.copyStatus || (scan.phase === "picking" ? t("正在选择文件夹…") : t("正在查找游戏…"))}</div>
        {:else}
                <section inert={scan.adding || scan.done} aria-labelledby="p-h-found" style="display: flex; flex-direction: column; gap: 6px">
          <div style="display: flex; align-items: center; gap: 12px">
            <h2 id="p-h-found" class="lbl" style="margin: 0; flex: 1">{t("找到")} {scan.list.length} {t("个")}</h2>
            {#if scan.pickable.length > 0}
              <button class="link" onclick={() => scan.toggleAll()}>{scan.allOn ? t("全不选") : t("全选")}</button>
            {/if}
          </div>
          {#if scan.list.length === 0}
            <div style="padding: 32px 0; text-align: center; font-size: 14px; color: var(--fg2)">{t("这一层没有游戏")}</div>
          {/if}
          {#each scan.list as g (g.id)}
            {@const locked = scanLocked(g)}
            {@const on = scan.isOn(g)}
            {@const link = locked ? null : scan.activeLink(g)}
            <div class="row" transition:unfold class:on class:off={locked && !g.setup}>
              <label class="pick">
                <input type="checkbox" checked={on} disabled={locked} onchange={() => scan.toggle(g)} />
                <span class="box" aria-hidden="true"><Icon name="check" size={12} stroke={2.2} /></span>
                <span style="display: flex; flex-direction: column; gap: 2px; min-width: 0">
                  <span lang={textLang(g.name)} class="ell" style="font-size: 15px">{g.name}</span>
                  <span class="mono ell" lang="ja">{displayWinPath(g.path)}</span>
                  {#if link}
                    <span class="link-note ell">{link.title === g.name ? t("将关联已有游戏") : t("将关联已有游戏「{0}」", link.title)}</span>
                  {/if}
                </span>
              </label>
              <div class="sub">
                <span class="program">
                  {#if locked}
                    <span class="mono ell" style="color: var(--fg2)">{g.exe}</span>
                    <ArchTag arch={scan.exeOf(g)?.arch} />
                  {:else}
                    <ExeSelect size="phone" label={t("{0} 的主程序", g.name)} options={g.exes.map((e) => ({ value: e.path, label: e.path, arch: e.arch }))} value={scan.exeOf(g)?.path ?? g.exe} onpick={(v) => scan.setExe(g, v)} />
                  {/if}
                </span>
                {#if !locked}
                  {#if !device.windowsNative}
                    <PhoneImportMini options={SCAN_ENC_OPTIONS} value={scan.encOf(g)} label={t("{0} 的编码", g.name)} onpick={(v) => scan.setEnc(g, v)} />
                  {/if}
                {/if}
                {#if g.setup}
              <span class="note" role="status">{t("暂不支持安装")}</span>
                {/if}
                {#if locked && !g.setup}
                  <span style="font-size: 12px; color: var(--fg3); white-space: nowrap">{scanNote(g)}</span>
                {/if}
              </div>
            </div>
          {/each}
        </section>
        {/if}
      {/if}
    </main>

    {#if !sheetOpen}
      <PhoneImportFooter>
        <button class="primary" onclick={() => scan.add()} disabled={!scan.canAdd}>{scan.addLabel}</button>
      </PhoneImportFooter>
    {/if}
  </div>

  {#if sheetOpen}
    <PhoneImportPermission oncancel={() => nav.back()} onscan={() => (sheetDone = true)} />
  {/if}
</PhoneImportPage>

<style>
  .status {
    padding: 36px 0;
    text-align: center;
    font-size: 14px;
    color: var(--fg2);
  }
  .status.err {
    color: var(--danger);
  }
  .note {
    font-size: 12px;
    color: var(--fg3);
    white-space: nowrap;
  }
  .link-note {
    font-size: var(--text-caption);
    color: var(--accent);
  }
  .base {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
  }
  :global([data-panels="cards"]) .body > div:has(.seg),
  :global([data-panels="cards"]) .body > section {
    background: var(--panel);
    box-shadow: var(--shadow);
    border-radius: 26px;
    padding: 16px;
  }
  :global([data-panels="cards"]) .body { gap: 18px; }
  :global([data-panels="cards"]) .row.on { background: var(--control-fill); }
  .body {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 86px) calc(var(--safe-left) + 20px);
    display: flex;
    flex-direction: column;
    gap: 28px;
    scrollbar-width: none;
  }
  .body::-webkit-scrollbar {
    display: none;
  }
  h1 {
    margin: 0;
    font-size: 26px;
    line-height: 1.3;
    font-weight: 600;
  }
  .lbl {
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  .seg {
    isolation: isolate;
    display: flex;
    padding: 2px;
    border-radius: 10px;
    background: var(--field);
    gap: 2px;
  }
  .seg button {
    all: unset;
    position: relative;
    transition: color var(--motion-base) ease;
    box-sizing: border-box;
    flex: 1;
    min-height: var(--control-height);
    display: grid;
    place-items: center;
    border-radius: var(--radius-control);
    font-size: var(--text-lead);
    color: var(--fg2);
    cursor: pointer;
    font-variant-numeric: tabular-nums;
  }
  .seg button.on {
    color: var(--fg);
    font-weight: 500;
  }
  .seg button.on::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    border-radius: inherit;
    background: var(--seg-on);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.1);
  }
  .link {
    font-size: 14px;
    padding: 10px 0;
    text-decoration: none;
  }
  .seg button:focus-visible,
  .link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .row {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 12px 14px;
    border-radius: 12px;
  }
  .row.on {
    background: var(--sel);
  }
  .row.off {
    opacity: 0.55;
  }
  .pick {
    display: flex;
    align-items: center;
    gap: 14px;
    min-width: 0;
    min-height: 44px;
    cursor: pointer;
  }
  .pick input {
    position: absolute;
    opacity: 0;
    pointer-events: none;
  }
  .box {
    flex: 0 0 auto;
    width: 20px;
    height: 20px;
    border-radius: 6px;
    box-sizing: border-box;
    border: 1.5px solid var(--fg3);
    display: grid;
    place-items: center;
    color: var(--on-accent);
  }
  .box :global(svg) {
    opacity: 0;
  }
  .row.on .box {
    background: var(--accent-fill);
    border-color: var(--accent-fill);
  }
  .row.on .box :global(svg) {
    opacity: 1;
  }
  .pick:focus-within .box {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .program { display: flex; align-items: center; gap: 7px; min-width: 0; flex: 1 1 auto; }
  .sub {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    padding-left: 34px;
  }
  @media (max-width: 360px) {
    .sub { padding-left: 0; }
  }
  .ell {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
</style>
