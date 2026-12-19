<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  let { compact = false }: { compact?: boolean } = $props();
</script>

<label class:compact>
  {#if !compact}<span>{t("封面大小")}</span>{/if}
  <input
    type="range"
    min="65"
    max="155"
    step="5"
    aria-label={t("封面大小")}
    value={Math.round(prefs.stickerScale * 100)}
    aria-valuetext={Math.round(prefs.stickerScale * 100) + "%"}
    oninput={(e) => setPref("stickerScale", Number(e.currentTarget.value) / 100)}
  />
  {#if !compact}<output>{Math.round(prefs.stickerScale * 100)}%</output>{/if}
</label>

<style>
  label {
    display: flex;
    align-items: center;
    gap: 14px;
    min-height: 44px;
    padding: 0 14px;
    font-size: 14px;
  }
  input {
    flex: 1;
    min-width: 0;
    width: 100%;
    margin: 0;
    accent-color: var(--accent-fill);
    cursor: pointer;
  }
  output {
    font-variant-numeric: tabular-nums;
    min-width: 4ch;
  }
  .compact {
    flex: none;
    min-height: 0;
    width: 84px;
    height: var(--tool-height);
    border-radius: 99px;
    background: var(--surface);
    box-shadow: 0 3px 8px #13234420;
  }
  @media (max-width: 1160px) {
    .compact {
      display: none;
    }
  }
</style>
