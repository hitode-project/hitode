<script lang="ts">
  interface Props {
    label: string;
    checked: boolean;
    onchange: (checked: boolean) => void;
    /** The phone's larger switch. */
    touch?: boolean;
  }

  let { label, checked, onchange, touch = false }: Props = $props();
</script>

<button class="sw" class:touch class:on={checked} role="switch" aria-checked={checked} aria-label={label} onclick={() => onchange(!checked)}></button>

<style>
  .sw {
    --w: 44px;
    --h: 26px;
    --knob: 20px;
    all: unset;
    box-sizing: border-box;
    position: relative;
    flex: 0 0 auto;
    width: var(--w);
    height: var(--h);
    border-radius: calc(var(--h) / 2);
    background: rgba(24, 24, 22, 0.2);
    cursor: pointer;
    transition: background var(--motion-fast) ease;
  }
  .sw.touch {
    --w: 48px;
    --h: 28px;
    --knob: 22px;
  }
  :global(:root[data-theme="dark"]) .sw {
    background: rgba(255, 255, 255, 0.2);
  }
  .sw::after {
    content: "";
    position: absolute;
    top: 3px;
    left: 3px;
    width: var(--knob);
    height: var(--knob);
    border-radius: calc(var(--knob) / 2);
    background: #ffffff;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.2);
    transition: transform var(--motion-fast) ease;
  }
  :global(:root[data-theme="dark"]) .sw::after {
    background: #ececea;
  }
  .sw.on,
  :global(:root[data-theme="dark"]) .sw.on {
    background: var(--accent-fill);
  }
  .sw.on::after,
  :global(:root[data-theme="dark"]) .sw.on::after {
    transform: translateX(calc(var(--w) - var(--knob) - 6px));
    background: var(--on-accent);
  }
  .sw:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @media (prefers-reduced-motion: reduce) {
    .sw,
    .sw::after {
      transition: none;
    }
  }
</style>
