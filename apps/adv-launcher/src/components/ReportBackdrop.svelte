<script lang="ts">
  // Blurred cover art behind the fullscreen launch and report screens.
  interface Props {
    cover: string;
    coverUrl?: string | undefined;
    /** Extra dimmed, blurred layer under a dialog. */
    dim?: boolean;
    /** The light spreads out as the screen opens. */
    bloom?: boolean;
  }

  let { cover, coverUrl, dim = false, bloom = false }: Props = $props();
</script>

<div class="backdrop" aria-hidden="true">
  <div class="bd {cover}" class:bloom style:background-size="cover" style:background-position="center" style:background-image={coverUrl ? `url("${coverUrl}")` : undefined}></div>
  <div class="scrim"></div>
  {#if dim}
    <div class="dim"></div>
  {/if}
</div>

<style>
  .backdrop {
    position: absolute;
    inset: 0;
    overflow: clip;
  }
  .bd {
    position: absolute;
    inset: -20%;
    filter: blur(90px) saturate(1.1);
    opacity: 0.55;
  }
  .bloom { animation: bloom 0.9s var(--ease-glide) both; }
  @keyframes bloom {
    from { opacity: 0; transform: scale(0.6); }
  }
  @media (prefers-reduced-motion: reduce) {
    .bloom { animation: none; }
  }
  .scrim {
    position: absolute;
    inset: 0;
    background: radial-gradient(55% 65% at 50% 42%, rgba(244, 244, 242, 0.5) 0%, rgba(244, 244, 242, 0.94) 100%);
  }
  :global(:root[data-theme="dark"]) .scrim {
    background: radial-gradient(55% 65% at 50% 42%, rgba(20, 20, 21, 0.45) 0%, rgba(20, 20, 21, 0.95) 100%);
  }
  .dim {
    position: absolute;
    inset: 0;
    background: rgba(24, 24, 22, 0.16);
    backdrop-filter: blur(6px);
    -webkit-backdrop-filter: blur(6px);
  }
  :global(:root[data-theme="dark"]) .dim {
    background: rgba(0, 0, 0, 0.45);
  }
</style>
