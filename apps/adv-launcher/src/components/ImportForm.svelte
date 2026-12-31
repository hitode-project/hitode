<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { t } from "../lib/i18n.svelte";
  import { device } from "../lib/device.svelte";
  import type { ImportPick } from "../lib/import-flow.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { textLang } from "../lib/text-lang";
  import ImportEncoding from "./ImportEncoding.svelte";
  import PhoneImportEncoding from "./PhoneImportEncoding.svelte";
  import ImportOption from "./ImportOption.svelte";
  import ImportVndb from "./ImportVndb.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";

  let { pick, phone = false }: { pick: ImportPick; phone?: boolean } = $props();
  const titleId = $props.id();
  const floating = $derived(appearance.cardPanels);
  const image = $derived(pick.cover?.choice.image ?? pick.work?.image);
  const originalTitle = $derived.by(() => {
    const name = pick.work?.title.trim();
    return name && pick.title.trim() !== name ? name : null;
  });
</script>

{#snippet artwork()}
  {#if image}
    {@const crop = pick.cover?.box}
    <div class="artwork" class:cropped={!!crop} style:--aspect={pick.cover?.ratio}>
      <img style:width={crop ? 100 / crop.w + "%" : undefined} style:height={crop ? 100 / crop.h + "%" : undefined}
        style:translate={crop ? (-100 * crop.x) + "% " + (-100 * crop.y) + "%" : undefined} src={image.thumbnail} alt="" referrerpolicy="no-referrer" class:blur={prefs.blurAdult && image.sexual >= 1} />
    </div>
  {/if}
{/snippet}

<div class="form" class:phone class:floating inert={pick.adding}>
  {#if pick.phase === "ready" && pick.inspection}
    {#if !phone && (floating || pick.cover)}
      {@render artwork()}
    {/if}
    <header>
      {#if !floating}
        <h1 lang={textLang(pick.title.trim() || pick.inspection.title)}>{pick.title.trim() || pick.inspection.title}</h1>
      {:else if !phone}
        <h1>{t("添加游戏")}</h1>
      {/if}
      <div class="mono" style="margin-top: 8px">{displayWinPath(pick.inspection.folder)}</div>
      {#if pick.canCopy}
        <button class="quiet" style="margin: 4px 0 0 -8px" onclick={() => void pick.copyToHitode()}>{t("复制到 Hitode…")}</button>
      {/if}
      {#if pick.inspection.inLibrary !== null}<div class="hint" style="margin-top: 6px">{t("这个文件夹里已有游戏")}</div>{/if}
      {#if pick.inspection.inLibrary === null && pick.inspection.linkGameTitle}
        <div class="hint" style="margin-top: 6px; color: var(--accent)">{t("将关联已有游戏「{0}」", pick.inspection.linkGameTitle)}</div>
      {/if}
    </header>

    {#if pick.noExe}
      <div class="empty" role="status">
        <div class="msg">{t("没找到程序")}</div>
        <div class="hint">{device.windowsNative ? t("这个文件夹里没有能运行的 Windows 程序") : t("这个文件夹里没有能运行的 32 位 Windows 程序")}</div>
        <button class="quiet" style="margin-left: var(--outdent)" onclick={() => void pick.pick()}>{t("重新选择文件夹…")}</button>
      </div>
    {:else}
      <div class="title-field">
        {#if phone && (floating || pick.cover) && image}
          {@render artwork()}
        {/if}
        <fieldset>
          <div class="title-head sec-head">
            <label class="lbl" for={titleId}>{t("标题")}</label>
            {#if originalTitle}
              <button
                type="button"
                class="quiet original"
                title={originalTitle}
                disabled={pick.adding}
                onclick={() => pick.setTitle(originalTitle)}
              >{t("使用作品原名")}</button>
            {/if}
          </div>
          <div class="linkf">
            <input id={titleId} type="text" lang={textLang(pick.title)} value={pick.title} oninput={(e) => pick.setTitle(e.currentTarget.value)} />
          </div>
        </fieldset>
      </div>
      {#if phone && floating}
        <div class="novels"><ImportVndb {pick} {phone} /></div>
      {/if}
      <div class="program">
        <fieldset>
          <legend class="lbl">{t("主程序")}</legend>
          <div class="stack">
            {#each pick.exes as x, i (x.name)}
              <ImportOption name="exe" checked={pick.exe === i} disabled={x.disabled} onpick={() => pick.pickExe(i)}>
                <span class="mono program-name">{x.name}</span>
                <span class="side-n">{x.disabled ? t("64 位程序") : x.candidate.inLibrary !== null ? t("已在库中") : x.size}</span>
              </ImportOption>
            {/each}
          </div>
        </fieldset>
      </div>
      {#if !device.windowsNative}
        <div class="encoding">
          {#if floating}
            <span class="lbl">{t("编码")}</span>
            <SettingsSeg label={t("编码")} variant={phone ? "phone" : "page"}
              options={pick.encs.map((e) => ({ value: e.k, label: t(e.label) }))}
              value={pick.enc} onpick={(v) => pick.pickEnc(v)} />
            {#each pick.encs as e (e.k)}
              {#if pick.enc === e.k}<div class="sample" lang={e.lang}>{e.preview}</div>{/if}
            {/each}
          {:else if phone}
            <PhoneImportEncoding choices={pick.encs} value={pick.enc} onpick={(v) => pick.pickEnc(v)} />
          {:else}
            <ImportEncoding choices={pick.encs} value={pick.enc} onpick={(v) => pick.pickEnc(v)} />
          {/if}
        </div>
      {/if}
      {#if !phone || !floating}
        <div class="novels"><ImportVndb {pick} {phone} /></div>
      {/if}
    {/if}
  {:else}
    <div class="status" class:err={pick.phase === "error"} role="status">
      {pick.phase === "error" ? pick.error : pick.copyStatus || (pick.phase === "picking" ? t("正在选择文件夹…") : t("正在读取文件夹…"))}
    </div>
    {#if pick.phase === "error"}
      <button class="quiet" style="align-self: center" onclick={() => void pick.pick()}>{t("重新选择文件夹…")}</button>
    {/if}
  {/if}
</div>

<style>
  .status {
    padding: 48px 0;
    text-align: center;
    font-size: 14px;
    color: var(--fg2);
  }
  .status.err {
    color: var(--danger);
  }
  .empty {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 8px;
  }
  .empty .msg {
    font-size: 15px;
    font-weight: 500;
  }
  .hint {
    font-size: 13px;
    color: var(--fg3);
  }
  h1 {
    margin: 0;
    overflow-wrap: anywhere;
    font-size: 26px;
    line-height: 1.25;
    font-weight: 600;
    letter-spacing: -0.005em;
  }
  fieldset {
    all: unset;
    display: block;
  }
  .lbl {
    margin: 0 0 12px;
    padding: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  .title-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin: 0 0 12px;
  }
  .title-head .lbl {
    margin: 0;
  }
  .original {
    height: auto;
    padding: 2px 8px;
    margin: -2px -8px;
    border-radius: 99px;
    font-size: 12px;
    line-height: 1.4;
    white-space: nowrap;
  }
  .stack {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .side-n {
    font-size: 12px;
    color: var(--fg3);
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .linkf {
    display: flex;
    align-items: center;
    height: 44px;
    padding: 0 14px;
    border-radius: 10px;
    background: var(--field);
  }
  .linkf:focus-within {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .linkf input {
    all: unset;
    flex: 1;
    min-width: 0;
    font-size: 13px;
    color: var(--fg);
  }
  .linkf input::placeholder {
    color: var(--fg3);
  }
  .form {
    display: flex;
    flex-direction: column;
    gap: 30px;
    min-width: 0;
  }
  .form.phone { gap: 24px; }
  .program-name { flex: 1; min-width: 0; overflow-wrap: anywhere; font-size: 14px; color: var(--fg); }
  .sample { font-size: 13px; color: var(--fg2); margin: 8px 4px 0; overflow-wrap: anywhere; }
  .floating { gap: 18px; }
  .floating .lbl { display: block; color: var(--accent); font-weight: 600; }
  .floating .linkf { background: var(--control-fill); border-radius: 99px; height: 46px; }
  .floating .linkf input { font-size: 14px; }
  .artwork {
    display: block;
    width: fit-content;
    max-width: 100%;
    overflow: hidden;
    border-radius: 24px;
    box-shadow: 0 0 0 5px var(--panel), 0 18px 32px -8px var(--shade, var(--line));
  }
  .artwork:not(.cropped) img { display: block; width: auto; height: auto; max-height: 330px; max-width: 100%; }
  .artwork.cropped { position: relative; aspect-ratio: var(--aspect); width: calc(330px * var(--aspect)); }
  .phone .artwork.cropped { width: calc(240px * var(--aspect)); }
  .form .artwork.cropped img { position: absolute; inset: 0 auto auto 0; max-width: none; max-height: none; }
  .artwork .blur { filter: blur(18px); transform: scale(1.28); }
  .form:not(.floating) .artwork { margin: 0 auto 12px; }
  .phone.floating { gap: 16px; }
  .phone.floating :is(.title-field, .novels, .program, .encoding, .empty, .status) {
    padding: 20px 18px;
    border-radius: 30px;
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .phone.floating .artwork { margin: -100px auto 20px; }
  .phone.floating .artwork:not(.cropped) img { max-height: 240px; }
  .phone.floating .title-field:has(.artwork) { margin-top: 86px; }
  .floating:not(.phone) .artwork { margin: 4px auto; }
  .phone .linkf input { font-size: 15px; }
  @media (min-width: 980px) {
    .floating:not(.phone):has(.artwork) {
      display: grid;
      grid-template-columns: 210px minmax(0, 1fr);
      align-items: start;
      column-gap: 40px;
    }
    .floating:not(.phone):has(.artwork) > * { grid-column: 2; }
    .floating:not(.phone):has(.artwork) > .artwork {
      grid-column: 1;
      grid-row: 1 / span 5;
      margin: 16px auto 0 -78px;
      max-width: calc(100% + 78px);
      position: sticky;
      top: 36px;
    }
  }
</style>
