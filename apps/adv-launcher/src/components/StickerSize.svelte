<script lang="ts">
  import { COLLAGE_GEARS, COLLAGE_GEAR_LABELS, collageGearIndex } from "../lib/collage";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";

  let {
    compact = false,
    onsize,
  }: {
    compact?: boolean;
    onsize: (value: number) => void;
  } = $props();

  const last = COLLAGE_GEARS.length - 1;
  const stop = $derived(collageGearIndex(prefs.stickerScale));
  const label = $derived(COLLAGE_GEAR_LABELS[stop]!);
  const ratio = $derived(stop / last);
</script>

<div class="sticker-size" class:compact title={`${t("封面大小")}: ${label}`}>
  {#if !compact}<span>{t("封面大小")}</span>{/if}
  <div class="slider" style:--pos={ratio}>
    <div class="track">
      <div class="rail"></div>
      <div class="fill"></div>
      {#each COLLAGE_GEARS as _, i (i)}
        <i class="tick" class:passed={i <= stop} style:left={`${(i / last) * 100}%`}></i>
      {/each}
      <div class="thumb"></div>
    </div>
    <input
      type="range"
      min="0"
      max={last}
      step="1"
      aria-label={t("封面大小")}
      value={stop}
      aria-valuetext={label}
      oninput={(e) => onsize(COLLAGE_GEARS[Number(e.currentTarget.value)]!)}
    />
  </div>
  {#if !compact}<output>{label}</output>{/if}
</div>

<style>
  .sticker-size {
    display: flex;
    align-items: center;
    gap: 14px;
    min-height: 44px;
    padding: 0 14px;
    font-size: 14px;
    box-sizing: border-box;
  }
  .slider {
    position: relative;
    flex: 1;
    min-width: 60px;
    height: 28px;
  }
  .track {
    position: absolute;
    inset: 0 8px;
  }
  .rail,
  .fill {
    position: absolute;
    top: 50%;
    height: 4px;
    margin-top: -2px;
    border-radius: 99px;
  }
  .rail {
    width: 100%;
    background: color-mix(in srgb, var(--surface-fg, var(--fg)) 16%, transparent);
  }
  .fill {
    width: 100%;
    background: var(--bar, var(--accent-fill));
    transform-origin: left center;
    transform: scaleX(var(--pos, 0));
    transition: transform var(--motion-base) var(--ease-glide);
  }
  .tick {
    position: absolute;
    top: 50%;
    width: 4px;
    height: 4px;
    margin: -2px 0 0 -2px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--surface-fg, var(--fg)) 28%, transparent);
    transition: background-color var(--motion-base) ease;
  }
  .tick.passed {
    background: var(--bar, var(--accent-fill));
  }
  .thumb {
    position: absolute;
    top: 50%;
    left: calc(var(--pos, 0) * 100%);
    width: 14px;
    height: 14px;
    margin: -7px 0 0 -7px;
    border-radius: 50%;
    background: var(--bar, var(--accent-fill));
    box-shadow:
      0 0 0 2px var(--surface, var(--panel)),
      0 2px 5px rgba(0, 0, 0, 0.22);
    transition: left var(--motion-base) var(--ease-glide);
  }
  input {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    margin: 0;
    opacity: 0;
    cursor: pointer;
  }
  .slider:has(input:focus-visible) .thumb {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  output {
    font-variant-numeric: tabular-nums;
    min-width: 2.5ch;
    text-align: right;
    font-weight: 600;
  }
  .compact {
    flex: none;
    min-height: 0;
    width: 96px;
    height: var(--tool-height);
    padding: 0 8px;
    border-radius: 99px;
    background: var(--surface);
    box-shadow:
      0 2px 2px #19253418,
      0 6px 12px #0a14351a;
  }
  @media (max-width: 1160px) {
    .compact {
      display: none;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .fill,
    .thumb,
    .tick {
      transition: none;
    }
  }
</style>
