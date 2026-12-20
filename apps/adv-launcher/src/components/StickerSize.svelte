<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { onDestroy } from "svelte";
  let { compact = false, onsize }: {
    compact?: boolean;
    onsize: (value: number, commit: boolean) => void;
  } = $props();
  let draft = $state<number>();
  const percent = $derived(draft ?? Math.round(prefs.stickerScale * 100));
  function finish() {
    if (draft === undefined) return;
    onsize(draft / 100, true);
    draft = undefined;
  }
  onDestroy(finish);
</script>

<label class:compact>
  {#if !compact}<span>{t("封面大小")}</span>{/if}
  <input
    type="range"
    min="65"
    max="155"
    step="5"
    aria-label={t("封面大小")}
    value={percent}
    aria-valuetext={percent + "%"}
    oninput={(e) => {
      draft = Number(e.currentTarget.value);
      onsize(draft / 100, false);
    }}
    onchange={finish}
    onpointerup={finish}
    onpointercancel={finish}
    onblur={finish}
  />
  {#if !compact}<output>{percent}%</output>{/if}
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
