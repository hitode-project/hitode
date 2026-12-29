<script lang="ts">
  import { BADGE_KINDS, CORNERS, placeBadge, type Corner } from "../lib/cover-badges";
  import { storageIcon } from "../lib/cover-badge-text";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref as set } from "../lib/settings-form.svelte";
  import type { Game } from "../lib/types";
  import Cover from "./Cover.svelte";
  import CoverBadges from "./CoverBadges.svelte";
  import DisplaySelect from "./DisplaySelect.svelte";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";

  const phone = $derived(device.phone);
  const touch = $derived(phone || device.touch);

  /** Has something to say in every corner. */
  const sample: Game = {
    id: "card-preview", title: "", brand: "", year: 0, cover: "cv1 scene1", codepage: 932, path: "", exe: "",
    lastPlayed: library.now - 3 * 86_400_000, playMinutes: 750, favorite: true, nsfw: false,
    offline: null, external: true, daily: [], history: {}, lastSummary: null, sessions30: 0,
  };

  function choice(corner: Corner): string {
    return t(BADGE_KINDS.find((kind) => kind.value === prefs.coverBadges[corner])!.label);
  }
</script>

<div class="section-stack">
  <section class="sec preview" aria-label={t("封面预览")}>
    <div class="card">
      <Cover game={sample}>
        {#snippet children()}<CoverBadges game={sample} />{/snippet}
      </Cover>
      {#if prefs.cardText !== "hidden"}
        <span class="title" style:text-align={prefs.cardText}>{t("示例游戏")}</span>
      {/if}
    </div>
  </section>
</div>
<div class="section-stack">
  <section class="sec" aria-labelledby="card-corners">
    <h2 id="card-corners">{t("角标位置")}</h2>
    {#each CORNERS as { key, label, turn } (key)}
      <div class="row">
        <span class="arrow" style:rotate="{turn}deg" aria-hidden="true"><Icon name="corner" size={15} stroke={1.7} /></span>
        <span class="t">{t(label)}</span>
        <DisplaySelect label={`${t(label)}: ${choice(key)}`} options={BADGE_KINDS} value={prefs.coverBadges[key]}
          onpick={(kind) => { if (kind !== "inherit") set("coverBadges", placeBadge(prefs.coverBadges, key, kind)); }} />
      </div>
    {/each}
    <p class="legend">
      <span><Icon name={storageIcon(false)} size={14} stroke={1.5} />{t("本地")}</span>
      <span><Icon name={storageIcon(true)} size={14} stroke={1.5} />{t("外部")}</span>
    </p>
  </section>
  <section class="sec" aria-labelledby="card-look">
    <h2 id="card-look">{t("卡片")}</h2>
    <div class="row">
      <span class="t">{t("卡片文字")}</span>
      <SettingsSeg
        variant={phone ? "phone" : "page"}
        label={t("卡片文字")}
        value={prefs.cardText}
        onpick={(v) => set("cardText", v)}
        options={[
          { value: "left", label: t("左对齐") },
          { value: "center", label: t("居中") },
          { value: "hidden", label: t("隐藏") },
        ]}
      />
    </div>
    <div class="row">
      <span class="t">{t("不可用时淡化卡片")}</span>
      <SettingsSwitch {touch} label={t("不可用时淡化卡片")} checked={prefs.dimOfflineCards}
        onchange={(v) => set("dimOfflineCards", v)} />
    </div>
  </section>
</div>

<style>
  .sec { min-width: 0; }
  h2 { margin: 0 0 4px; font-size: 12px; font-weight: 500; color: var(--fg3); }
  .preview { display: grid; place-items: center; }
  .card { width: 168px; display: grid; gap: 10px; padding: 8px 0; }
  .card > :global(.cv) { border-radius: var(--cover-radius); }
  .title { font-size: 14px; font-weight: 600; line-height: 1.5; }
  .row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px 12px;
    min-height: var(--row-height);
    border-bottom: 1px solid var(--line);
  }
  .t { flex: 1 1 auto; min-width: 0; font-size: var(--row-size); }
  .arrow {
    flex: none;
    display: grid;
    place-items: center;
    width: 28px;
    height: 28px;
    border-radius: 9px;
    background: var(--field);
    color: var(--accent);
  }
  .legend { display: flex; flex-wrap: wrap; gap: 4px 18px; margin: 10px 0 0; font-size: 12px; line-height: 1.6; color: var(--fg3); }
  .legend span { display: inline-flex; align-items: center; gap: 6px; }
</style>
